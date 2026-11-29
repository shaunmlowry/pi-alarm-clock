//! Weather domain (slice 5): snapshot model, backoff store, scheduler
//! dispatch decision, and the Open-Meteo / PirateWeather fetch adapters.
//!
//! Extracted from the `main` bootstrap so the weather model is a self-contained
//! unit rather than living inside the 4k-line binary root. `main` re-exports the
//! public types (`WeatherSnapshot`, `WeatherStore`, `WeatherRetryState`) so
//! downstream modules keep importing them from the crate root.

use crate::channel::Cmd;
use rusqlite::Connection;
use serde_json::Value as JsonValue;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tokio::sync::mpsc;
use tracing::{info, warn};

// ── Weather Store ────────────────────────────────────────────────────────────

/// Weather data store holding the last successful snapshot
#[derive(Debug, Clone)]
pub struct WeatherStore {
    /// Last successful weather snapshot
    last_snapshot: Option<WeatherSnapshot>,
    /// Backoff retry state
    retry_state: WeatherRetryState,
    /// True while a `Cmd::FetchWeather` has been dispatched and its
    /// `Reply::WeatherResult` has not yet been processed by the drain timer.
    /// Prevents the scheduler from stacking redundant fetches while one is
    /// already pending (especially important now that a wedged endpoint can
    /// hold a fetch open for up to the 10 s request timeout).
    fetch_in_flight: bool,
    /// True while a `Cmd::GeocodeCity` has been dispatched and its
    /// `Reply::GeocodeResult` has not yet been processed by the drain timer.
    /// Used when the configured location is city-only (no lat/lon) and the
    /// coordinates must be resolved before weather can be fetched.
    geocode_in_flight: bool,
}

/// Weather retry state for backoff
#[derive(Debug, Clone)]
pub struct WeatherRetryState {
    /// Number of consecutive failures
    failure_count: u32,
    /// Next retry time
    next_retry: Option<std::time::Instant>,
}

/// A complete weather data snapshot from Open-Meteo.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WeatherSnapshot {
    /// Current temperature in °C
    pub current_temp: f64,
    /// Today's high temperature in °C
    pub today_high: f64,
    /// Today's low temperature in °C
    pub today_low: f64,
    /// Tomorrow's high temperature in °C
    pub tomorrow_high: f64,
    /// Tomorrow's low temperature in °C
    pub tomorrow_low: f64,
    /// Wind speed in km/h
    pub wind_speed: f64,
    /// Wind direction in degrees
    pub wind_direction: i32,
    /// Humidity percentage
    pub humidity: f64,
    /// Shortwave radiation in W/m²
    pub shortwave_radiation: f64,
    /// WMO weather code
    pub wmo_code: i32,
    /// When this snapshot was fetched
    pub fetched_at: SystemTime,
}

impl WeatherStore {
    /// Create a new WeatherStore
    pub fn new() -> Self {
        Self {
            last_snapshot: None,
            retry_state: WeatherRetryState {
                failure_count: 0,
                next_retry: None,
            },
            fetch_in_flight: false,
            geocode_in_flight: false,
        }
    }

    /// Get the current weather snapshot
    pub fn get_snapshot(&self) -> Option<&WeatherSnapshot> {
        self.last_snapshot.as_ref()
    }

    /// Update with a new successful snapshot and clear the fetch-in-flight
    /// flag. Resets the backoff state (a fetch succeeded).
    pub fn update_snapshot(&mut self, snapshot: WeatherSnapshot) {
        self.last_snapshot = Some(snapshot);
        self.record_success();
        self.fetch_in_flight = false;
    }

    /// Record a successful round-trip (geocode or fetch): reset the backoff
    /// state. Does not touch the snapshot or in-flight flags.
    pub fn record_success(&mut self) {
        self.retry_state.failure_count = 0;
        self.retry_state.next_retry = None;
    }

    /// Handle a failure (geocode or fetch): apply exponential backoff and
    /// clear whichever in-flight flag is set. Because geocode and fetch are
    /// mutually exclusive in time (geocode only runs while coordinates are
    /// unknown; fetch only runs once they're known), at most one in-flight
    /// flag is ever set, so clearing both is safe.
    pub fn handle_failure(&mut self) {
        self.retry_state.failure_count += 1;
        // Exponential backoff: 1min, 2min, 4min, 8min, max 16min
        let delay_secs = std::cmp::min(60 * (1 << (self.retry_state.failure_count - 1)), 60 * 16);
        self.retry_state.next_retry =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_secs));
        self.fetch_in_flight = false;
        self.geocode_in_flight = false;
    }

    // ── fetch-in-flight ───────────────────────────────────────────────────

    pub fn mark_fetch_in_flight(&mut self) {
        self.fetch_in_flight = true;
    }

    /// Clear the fetch-in-flight flag without touching snapshot/backoff
    /// state. Used when a dispatch was attempted but never reached the worker
    /// (e.g. the command channel was full) so the next tick can retry.
    pub fn clear_fetch_in_flight(&mut self) {
        self.fetch_in_flight = false;
    }

    pub fn fetch_in_flight(&self) -> bool {
        self.fetch_in_flight
    }

    // ── geocode-in-flight ────────────────────────────────────────────────

    pub fn mark_geocode_in_flight(&mut self) {
        self.geocode_in_flight = true;
    }

    /// Clear the geocode-in-flight flag without touching backoff state.
    pub fn clear_geocode_in_flight(&mut self) {
        self.geocode_in_flight = false;
    }

    pub fn geocode_in_flight(&self) -> bool {
        self.geocode_in_flight
    }

    // ── backoff / cadence queries ────────────────────────────────────────

    /// True while a recent failure has placed us inside a backoff window whose
    /// retry time has not yet elapsed. While true, steady-state (30-min)
    /// fetches and geocode attempts are suppressed; the scheduler fires a
    /// retry once `next_retry` is reached instead.
    pub fn in_backoff(&self) -> bool {
        match self.retry_state.next_retry {
            Some(time) => std::time::Instant::now() < time,
            None => false,
        }
    }

    /// Check if a retry is due (backoff window elapsed).
    pub fn is_retry_due(&self) -> bool {
        match self.retry_state.next_retry {
            Some(time) => std::time::Instant::now() >= time,
            None => false,
        }
    }

    /// Check if a steady-state (cadence) fetch is due: not in a backoff
    /// window, no pending retry, and either we have no snapshot yet or the
    /// last successful snapshot is older than `interval`.
    pub fn is_steady_due(&self, interval: std::time::Duration) -> bool {
        if self.in_backoff() || self.is_retry_due() {
            return false;
        }
        match &self.last_snapshot {
            None => true,
            Some(s) => s
                .fetched_at
                .elapsed()
                .map(|d| d >= interval)
                .unwrap_or(true),
        }
    }
}

impl Default for WeatherStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Steady-state weather refresh interval (30 minutes).
pub const WEATHER_STEADY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

// ── Location resolution ──────────────────────────────────────────────────────

/// The persisted weather location, or the city to geocode into one. `Known`
/// when both lat/lon are present and parseable; `Unknown` otherwise
/// (city-only configuration) — the city is returned so the scheduler can
/// geocode it to resolve coordinates.
pub enum LocationState {
    Known { lat: f64, lon: f64 },
    Unknown { city: String },
}

/// Read the persisted weather location from the config store.
///
/// Returns `Known` only when both lat and lon are present and parseable.
/// Otherwise returns `Unknown` with the persisted city name (falling back to
/// the compiled default city if even the city is missing — which should not
/// happen because boot seeding always sets it).
pub fn read_weather_location(conn: &Arc<Mutex<Connection>>) -> LocationState {
    let (city, lat_opt, lon_opt) = if let Ok(g) = conn.lock() {
        let store = crate::database::ConfigStore::new(&*g);
        let city = store
            .get("weather_city")
            .ok()
            .flatten()
            .unwrap_or_else(|| crate::config::DEFAULT_WEATHER_CITY.to_string());
        let lat_opt = store
            .get("weather_lat")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<f64>().ok());
        let lon_opt = store
            .get("weather_lon")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<f64>().ok());
        (city, lat_opt, lon_opt)
    } else {
        (crate::config::DEFAULT_WEATHER_CITY.to_string(), None, None)
    };

    match (lat_opt, lon_opt) {
        (Some(lat), Some(lon)) => LocationState::Known { lat, lon },
        _ => LocationState::Unknown { city },
    }
}

// ── Scheduler decision ───────────────────────────────────────────────────────

/// Decide whether a weather action is due and, if so, dispatch it.
///
/// This is the single decision point for the weather scheduler. It reads the
/// persisted location and the [`WeatherStore`] backoff state, then either:
///
/// - **Coordinates known**: dispatch `Cmd::FetchWeather` when a fetch is due
///   (steady 30-min cadence, or a backoff retry). Suppressed while a fetch is
///   already in flight or while in a backoff window (the retry fires at
///   `next_retry` instead).
/// - **Coordinates unknown** (city-only config, not yet geocoded): dispatch
///   `Cmd::GeocodeCity` to resolve the city into lat/lon. The resolved
///   coordinates are persisted by the drain timer's `Reply::GeocodeResult`
///   handler, after which this scheduler switches to the fetch path. Geocode
///   attempts share the same backoff as fetches, so a failing geocode (e.g.
///   geocoding API down) backs off rather than hammering.
///
/// The relevant in-flight flag is set on dispatch and cleared by the drain
/// timer when the worker's reply arrives. If `try_send` fails (channel
/// full/closed) the flag is cleared immediately so the next tick can retry.
pub fn maybe_dispatch_weather(
    cmd_tx: &mpsc::Sender<Cmd>,
    conn: &Arc<Mutex<Connection>>,
    weather_store: &Arc<Mutex<WeatherStore>>,
) {
    let location = read_weather_location(conn);

    match location {
        LocationState::Known { lat, lon } => {
            // ── Fetch path ───────────────────────────────────────────────
            let reason: &'static str = match weather_store.lock() {
                Ok(ws) => {
                    if ws.fetch_in_flight() {
                        return;
                    } else if ws.is_retry_due() {
                        "retry"
                    } else if ws.is_steady_due(WEATHER_STEADY_INTERVAL) {
                        "steady"
                    } else {
                        return;
                    }
                }
                Err(_) => return,
            };

            if let Ok(mut ws) = weather_store.lock() {
                ws.mark_fetch_in_flight();
            }

            match cmd_tx.try_send(Cmd::FetchWeather { lat, lon }) {
                Ok(()) => info!(
                    reason = reason,
                    lat, lon, "weather: dispatched FetchWeather command"
                ),
                Err(e) => {
                    warn!(
                        error = %e,
                        "weather: could not dispatch FetchWeather (channel full/closed)"
                    );
                    if let Ok(mut ws) = weather_store.lock() {
                        ws.clear_fetch_in_flight();
                    }
                }
            }
        }
        LocationState::Unknown { city } => {
            // ── Geocode path (city-only config) ──────────────────────────
            // Geocode as soon as we're not in a backoff window or once the
            // retry is due. Suppressed while a geocode is already in flight.
            let due = match weather_store.lock() {
                Ok(ws) => !ws.geocode_in_flight() && (!ws.in_backoff() || ws.is_retry_due()),
                Err(_) => return,
            };
            if !due {
                return;
            }

            if let Ok(mut ws) = weather_store.lock() {
                ws.mark_geocode_in_flight();
            }

            match cmd_tx.try_send(Cmd::GeocodeCity { city: city.clone() }) {
                Ok(()) => info!(
                    city = %city,
                    "weather: dispatched GeocodeCity command (city-only config)"
                ),
                Err(e) => {
                    warn!(
                        error = %e,
                        "weather: could not dispatch GeocodeCity (channel full/closed)"
                    );
                    if let Ok(mut ws) = weather_store.lock() {
                        ws.clear_geocode_in_flight();
                    }
                }
            }
        }
    }
}

// ── Fetch adapters ───────────────────────────────────────────────────────────

/// Fetch weather data from Open-Meteo API
pub async fn fetch_weather_data(
    lat: f64,
    lon: f64,
    base_url: &str,
) -> Result<WeatherSnapshot, Box<dyn std::error::Error + Send + Sync>> {
    // Build the client with explicit timeouts so a wedged endpoint (e.g. TCP
    // connects but the TLS handshake never completes — observed with
    // api.open-meteo.com) fails fast instead of hanging the serial tokio
    // worker for minutes. This lets the exponential backoff in `WeatherStore`
    // engage promptly and keeps the worker responsive for other commands.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(8))
        .build()?;

    // Open-Meteo API endpoint for current weather, daily forecast, and
    // shortwave radiation. The base URL is configurable so the endpoint can
    // be overridden without a code change.
    let url = format!(
        "{base_url}?latitude={lat}&longitude={lon}&current=temperature_2m,wind_speed_10m,wind_direction_10m,relative_humidity_2m,shortwave_radiation,weather_code&daily=temperature_2m_max,temperature_2m_min&forecast_days=2",
    );

    let response = client.get(&url).send().await?;
    let json: JsonValue = response.json().await?;

    // Parse current weather data
    let current = json.get("current").ok_or("Missing current data")?;
    let current_temp = current
        .get("temperature_2m")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let wind_speed = current
        .get("wind_speed_10m")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let wind_direction = current
        .get("wind_direction_10m")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    let humidity = current
        .get("relative_humidity_2m")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let shortwave_radiation = current
        .get("shortwave_radiation")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let wmo_code = current
        .get("weather_code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;

    // Parse daily forecast data
    let daily = json.get("daily").ok_or("Missing daily data")?;
    let temperatures_max = daily
        .get("temperature_2m_max")
        .and_then(|v| v.as_array())
        .ok_or("Missing temperature_2m_max")?;
    let temperatures_min = daily
        .get("temperature_2m_min")
        .and_then(|v| v.as_array())
        .ok_or("Missing temperature_2m_min")?;

    let today_high = temperatures_max
        .first()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let today_low = temperatures_min
        .first()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let tomorrow_high = temperatures_max
        .get(1)
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let tomorrow_low = temperatures_min
        .get(1)
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);

    Ok(WeatherSnapshot {
        current_temp,
        today_high,
        today_low,
        tomorrow_high,
        tomorrow_low,
        wind_speed,
        wind_direction,
        humidity,
        shortwave_radiation,
        wmo_code,
        fetched_at: SystemTime::now(),
    })
}

/// Map a PirateWeather (DarkSky-style) icon string to the nearest WMO weather
/// code understood by the icon renderer (`weather_icons::wmo_to_slug`).
/// PirateWeather's icon set is coarser than WMO, so this is a best-effort
/// approximation.
pub fn pirateweather_icon_to_wmo(icon: &str) -> i32 {
    match icon {
        "clear-day" | "clear-night" | "wind" | "tornado" => 0,
        "partly-cloudy-day" | "partly-cloudy-night" => 2,
        "cloudy" => 3,
        "fog" => 45,
        "drizzle" => 51,
        "rain" => 63,
        "sleet" => 66,
        "snow" => 73,
        "hail" => 96,
        "thunderstorm" => 95,
        _ => 0,
    }
}

/// Fetch weather data from the PirateWeather API (DarkSky-compatible) as a
/// fallback when Open-Meteo is unavailable.
///
/// Uses `units=ca` so temperature is reported in °C and wind speed in km/h,
/// matching the units stored in [`WeatherSnapshot`]. PirateWeather does not
/// provide shortwave radiation, so that field is reported as `0.0` (the
/// brightness controller treats a missing radiation value as “no sun”, which
/// is the safe fallback for nighttime / overcast anyway).
pub async fn fetch_weather_data_pirateweather(
    lat: f64,
    lon: f64,
    base_url: &str,
    api_key: &str,
) -> Result<WeatherSnapshot, Box<dyn std::error::Error + Send + Sync>> {
    // Same timeout policy as the primary fetch.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(8))
        .build()?;

    // DarkSky-style endpoint: {base}/{key}/{lat},{lon}?units=ca&exclude=...
    let url =
        format!("{base_url}/{api_key}/{lat},{lon}?units=ca&exclude=minutely,hourly,alerts,flags");

    let response = client.get(&url).send().await?;
    let json: JsonValue = response.json().await?;

    let current = json
        .get("currently")
        .ok_or("PirateWeather: missing 'currently' object")?;
    let current_temp = current
        .get("temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let wind_speed = current
        .get("windSpeed")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let wind_direction = current
        .get("windBearing")
        .and_then(|v| v.as_i64())
        .unwrap_or(0) as i32;
    // PirateWeather reports humidity as a fraction in [0, 1]; the snapshot
    // stores a percentage.
    let humidity = current
        .get("humidity")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0)
        * 100.0;
    let icon = current
        .get("icon")
        .and_then(|v| v.as_str())
        .unwrap_or("clear-day");
    let wmo_code = pirateweather_icon_to_wmo(icon);

    let daily = json
        .get("daily")
        .ok_or("PirateWeather: missing 'daily' object")?;
    let data = daily
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or("PirateWeather: missing 'daily.data' array")?;
    let today = data
        .first()
        .ok_or("PirateWeather: 'daily.data' has no today entry")?;
    // Tomorrow may be absent near the end of the forecast window; fall back to
    // today's values rather than failing the whole fetch.
    let tomorrow = data.get(1).unwrap_or(today);
    let today_high = today
        .get("temperatureHigh")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let today_low = today
        .get("temperatureLow")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let tomorrow_high = tomorrow
        .get("temperatureHigh")
        .and_then(|v| v.as_f64())
        .unwrap_or(today_high);
    let tomorrow_low = tomorrow
        .get("temperatureLow")
        .and_then(|v| v.as_f64())
        .unwrap_or(today_low);

    Ok(WeatherSnapshot {
        current_temp,
        today_high,
        today_low,
        tomorrow_high,
        tomorrow_low,
        wind_speed,
        wind_direction,
        humidity,
        shortwave_radiation: 0.0,
        wmo_code,
        fetched_at: SystemTime::now(),
    })
}

/// Fetch weather data, trying the primary provider (Open-Meteo) first and
/// falling back to PirateWeather when an API key is configured and the
/// primary fetch fails.
///
/// This is the single entry point used by the tokio worker's `FetchWeather`
/// arm. When no PirateWeather key is configured, behaviour is identical to
/// calling `fetch_weather_data` directly.
pub async fn fetch_weather_with_fallback(
    lat: f64,
    lon: f64,
    cfg: &crate::config::WeatherConfig,
) -> Result<WeatherSnapshot, Box<dyn std::error::Error + Send + Sync>> {
    match fetch_weather_data(lat, lon, &cfg.open_meteo_url).await {
        Ok(snapshot) => Ok(snapshot),
        Err(primary_err) => {
            if let Some(key) = cfg.pirateweather_api_key.as_deref() {
                warn!(
                    error = %primary_err,
                    "primary weather fetch (Open-Meteo) failed; trying PirateWeather fallback"
                );
                match fetch_weather_data_pirateweather(lat, lon, &cfg.pirateweather_url, key).await
                {
                    Ok(snapshot) => {
                        info!(
                            temp = snapshot.current_temp,
                            wmo = snapshot.wmo_code,
                            "weather fetch successful via PirateWeather fallback"
                        );
                        Ok(snapshot)
                    }
                    Err(fallback_err) => {
                        warn!(error = %fallback_err, "PirateWeather fallback also failed");
                        Err(format!(
                            "primary (Open-Meteo): {primary_err}; fallback (PirateWeather): {fallback_err}"
                        )
                        .into())
                    }
                }
            } else {
                Err(primary_err)
            }
        }
    }
}

/// Fetch geocoding data from Open-Meteo Geocoding API
pub async fn fetch_geocoding_data(
    city: &str,
) -> Result<(f64, f64, String), Box<dyn std::error::Error + Send + Sync>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(8))
        .build()?;

    // Open-Meteo Geocoding API endpoint
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=1&language=en&format=json",
        city
    );

    let response = client.get(&url).send().await?;
    let json: JsonValue = response.json().await?;

    // Parse geocoding results
    let results = json
        .get("results")
        .and_then(|v| v.as_array())
        .ok_or("Missing results")?;
    let first_result = results.first().ok_or("No geocoding results found")?;

    let lat = first_result
        .get("latitude")
        .and_then(|v| v.as_f64())
        .ok_or("Missing latitude")?;
    let lon = first_result
        .get("longitude")
        .and_then(|v| v.as_f64())
        .ok_or("Missing longitude")?;
    let name = first_result
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("Missing name")?
        .to_string();

    Ok((lat, lon, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: WeatherStore handles successful updates and failures correctly
    #[test]
    fn weather_store_handles_updates_and_failures() {
        let mut store = WeatherStore::new();

        // Initially no snapshot
        assert!(store.get_snapshot().is_none());

        // Add a snapshot
        let snapshot = WeatherSnapshot {
            current_temp: 20.0,
            today_high: 25.0,
            today_low: 15.0,
            tomorrow_high: 27.0,
            tomorrow_low: 17.0,
            wind_speed: 10.0,
            wind_direction: 180,
            humidity: 60.0,
            shortwave_radiation: 500.0,
            wmo_code: 0,
            fetched_at: std::time::SystemTime::now(),
        };

        store.update_snapshot(snapshot);
        assert!(store.get_snapshot().is_some());
        assert_eq!(store.get_snapshot().unwrap().current_temp, 20.0);

        // Handle a failure
        store.handle_failure();
        assert!(store.get_snapshot().is_some()); // Still has the old data

        // Check retry logic
        assert!(!store.is_retry_due()); // Should not be due immediately
    }
}
