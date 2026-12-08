use anyhow::{Context, Result, ensure};
use axum::body::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use geo::Contains;
use geotiff::GeoTiff;
use serde::Deserialize;
use std::{io::Cursor, sync::LazyLock, time::Duration};

use crate::types::{Latitude, Longitude, RadiusKm};

const API: &str = "https://radar-api.protezionecivile.it";
const ORIGIN: &str = "https://radar.protezionecivile.it";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const NODATA: f32 = -9000.0; // DPC uses -9999; anything this low is missing.

/// Marks cells the radar covers but sees nothing in. Only VMI and ETM use it, the
/// other products report 0 there. DPC doesn't document it.
const NO_ECHO: f32 = -9998.0;

static FROM_PROJ: LazyLock<proj4rs::Proj> = LazyLock::new(|| {
    proj4rs::Proj::from_proj_string("+proj=longlat +datum=WGS84 +no_defs").unwrap()
});

static TO_PROJ: LazyLock<proj4rs::Proj> = LazyLock::new(|| {
    proj4rs::Proj::from_proj_string(
        "+proj=tmerc +lat_0=42 +lon_0=12.5 +k=1 +x_0=0 +y_0=0 +ellps=WGS84 +units=m +no_defs",
    )
    .unwrap()
});

/// Extent of the grid shared by all DPC products, in `TO_PROJ` meters.
static GRID_EXTENT: LazyLock<geo::Rect<f64>> = LazyLock::new(|| {
    geo::Rect::new(
        geo::coord! { x: -600_000.0, y: -750_000.0 },
        geo::coord! { x: 600_000.0, y: 650_000.0 },
    )
});

/// Area to monitor, centered on a point of the DPC grid.
#[derive(Debug, Clone, Copy)]
pub struct Region {
    center: geo::Coord<f64>,
    radius_km: f64,
}

impl Region {
    pub fn new(lat: Latitude, lon: Longitude, radius_km: RadiusKm) -> Result<Self> {
        let mut point = (lon.to_radians(), lat.to_radians(), 0.0);
        proj4rs::transform::transform(&FROM_PROJ, &TO_PROJ, &mut point)
            .context("projecting the location onto the DPC grid")?;

        let center = geo::coord! { x: point.0, y: point.1 };
        ensure!(
            GRID_EXTENT.contains(&center),
            "location {}, {} is outside the DPC radar grid",
            *lat,
            *lon
        );

        Ok(Self {
            center,
            radius_km: *radius_km,
        })
    }
}

/// A product's values around a location. NaN means DPC has no data there.
#[derive(Debug, Clone, Copy)]
pub struct DpcSample {
    /// Value at the location.
    pub center: f32,
    /// Maximum within the radius.
    pub area: f32,
}

impl DpcSample {
    /// Samples every `step` meters within `radius` meters of the location.
    /// `raw_at` reads the raster at an offset from it, in meters.
    fn new(step: f64, radius: f64, raw_at: impl Fn(f64, f64) -> Option<f32>) -> Self {
        let value_at = |x, y| match raw_at(x, y) {
            Some(NO_ECHO) => 0.0,
            Some(v) if v > NODATA => v,
            _ => f32::NAN,
        };

        let cells = (radius / step) as i32;
        let offsets = || (-cells..=cells).map(|i| f64::from(i) * step);
        let area = offsets()
            .flat_map(|y| offsets().map(move |x| (x, y)))
            .filter(|(x, y)| x.hypot(*y) <= radius)
            .map(|(x, y)| value_at(x, y))
            .fold(f32::NAN, f32::max);

        Self {
            center: value_at(0.0, 0.0),
            area,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DpcProduct {
    VerticalMaximumIntensity,
    SurfaceRainfallIntensity,
    VerticallyIntegratedLiquid,
    EchoTopMap,
    ProbabilityOfHail,
}

impl DpcProduct {
    pub fn as_str(&self) -> &str {
        match self {
            DpcProduct::VerticalMaximumIntensity => "VMI",
            DpcProduct::SurfaceRainfallIntensity => "SRI",
            DpcProduct::VerticallyIntegratedLiquid => "VIL",
            DpcProduct::ProbabilityOfHail => "POH",
            DpcProduct::EchoTopMap => "ETM",
        }
    }
}

pub struct DpcClient {
    client: reqwest::Client,
}

impl DpcClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .build()?,
        })
    }

    pub async fn fetch_latest_at(
        &self,
        product: DpcProduct,
        region: Region,
    ) -> Result<(DateTime<Utc>, DpcSample)> {
        let time = self.latest_time(product).await?;
        let bytes = self.download(product, time).await?;

        // `geotiff` can panic on malformed files. On the blocking pool that
        // surfaces as an error instead of taking down the refresh loop.
        let sample = tokio::task::spawn_blocking(move || Self::decode(bytes, region)).await??;

        Ok((time, sample))
    }

    fn decode(bytes: Bytes, region: Region) -> Result<DpcSample> {
        let grid = GeoTiff::read(Cursor::new(bytes))?;

        // All DPC products share one grid geometry; derive the cell size from
        // the model extent (1 km for DPC).
        let ext = grid.model_extent();
        let step = ext.width() / grid.raster_width as f64;

        grid.get_value_at::<f32>(&region.center, 0)
            .context("location is outside DPC radar coverage")?;

        Ok(DpcSample::new(step, region.radius_km * 1000.0, |x, y| {
            grid.get_value_at(&(region.center + geo::coord! { x: x, y: y }), 0)
        }))
    }

    async fn latest_time(&self, product: DpcProduct) -> Result<DateTime<Utc>> {
        #[derive(Deserialize)]
        struct LatestResponse {
            #[serde(rename = "lastProducts")]
            last_products: Vec<Latest>,
        }

        #[derive(Deserialize)]
        struct Latest {
            time: i64,
        }

        let resp: LatestResponse = self
            .client
            .get(format!("{API}/findLastProductByType"))
            .query(&[("type", product.as_str())])
            .header("origin", ORIGIN)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        resp.last_products
            .first()
            .map(|l| l.time)
            .and_then(|t| Utc.timestamp_millis_opt(t).single())
            .context("No product available")
    }

    async fn download(&self, product: DpcProduct, time: DateTime<Utc>) -> Result<Bytes> {
        #[derive(Deserialize)]
        struct Download {
            url: String,
        }

        let download: Download = self
            .client
            .post(format!("{API}/downloadProduct"))
            .header("origin", ORIGIN)
            .json(&serde_json::json!({ "productType": product.as_str(), "productDate": time.timestamp_millis() }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;

        let bytes = self
            .client
            .get(&download.url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;

        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(lat: f64, lon: f64) -> Result<Region> {
        Region::new(
            Latitude::try_new(lat)?,
            Longitude::try_new(lon)?,
            RadiusKm::try_new(20.0)?,
        )
    }

    #[test]
    fn accepts_locations_in_italy() {
        for (lat, lon) in [(45.46, 9.19), (41.9, 12.5), (35.5, 12.6), (46.5, 11.35)] {
            assert!(region(lat, lon).is_ok(), "{lat}, {lon}");
        }
    }

    #[test]
    fn rejects_locations_off_the_grid() {
        for lat in -90..=90 {
            for lon in -180..=180 {
                if !(34..=49).contains(&lat) || !(3..=22).contains(&lon) {
                    assert!(region(lat.into(), lon.into()).is_err(), "{lat}, {lon}");
                }
            }
        }
    }

    #[test]
    fn area_is_a_circle() {
        let farthest = |radius| DpcSample::new(1000.0, radius, |x, y| Some(x.hypot(y) as f32)).area;

        assert_eq!(farthest(20_000.0), 20_000.0);
        assert_eq!(farthest(1_500.0), 1000_f64.hypot(1000.0) as f32);
        assert_eq!(farthest(500.0), 0.0);
    }

    #[test]
    fn tells_clear_sky_from_missing_data() {
        let clear = DpcSample::new(1000.0, 2000.0, |_, _| Some(-9998.0));
        assert_eq!((clear.center, clear.area), (0.0, 0.0));

        for raw in [Some(-9999.0), None] {
            let missing = DpcSample::new(1000.0, 2000.0, |_, _| raw);
            assert!(missing.center.is_nan() && missing.area.is_nan());
        }
    }

    #[test]
    fn area_ignores_missing_cells() {
        let sample = DpcSample::new(1000.0, 2000.0, |x, _| {
            Some(if x > 0.0 { 35.0 } else { -9999.0 })
        });

        assert!(sample.center.is_nan());
        assert_eq!(sample.area, 35.0);
    }
}
