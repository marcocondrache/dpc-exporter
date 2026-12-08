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

#[derive(Debug, Clone)]
pub struct DpcGrid {
    grid: Vec<f32>,
}

impl DpcGrid {
    pub fn center(&self) -> f32 {
        self.grid[self.grid.len() / 2]
    }

    pub fn max(&self) -> f32 {
        self.grid
            .iter()
            .copied()
            .filter(|v| !v.is_nan())
            .fold(f32::NAN, f32::max)
    }
}

#[cfg(test)]
impl From<Vec<f32>> for DpcGrid {
    fn from(grid: Vec<f32>) -> Self {
        Self { grid }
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
    ) -> Result<(DateTime<Utc>, DpcGrid)> {
        let time = self.latest_time(product).await?;
        let bytes = self.download(product, time).await?;

        // `geotiff` can panic on malformed files. On the blocking pool that
        // surfaces as an error instead of taking down the refresh loop.
        let grid = tokio::task::spawn_blocking(move || Self::decode(bytes, region)).await??;

        Ok((time, grid))
    }

    fn decode(bytes: Bytes, region: Region) -> Result<DpcGrid> {
        let grid = GeoTiff::read(Cursor::new(bytes))?;

        // All DPC products share one grid geometry; derive the cell size from
        // the model extent (1 km for DPC).
        let ext = grid.model_extent();
        let step = ext.width() / grid.raster_width as f64;

        grid.get_value_at::<f32>(&region.center, 0)
            .context("location is outside DPC radar coverage")?;

        Ok(Self::crop(
            &grid,
            step,
            region.radius_km.ceil() as usize,
            region.center,
        ))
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

    fn crop(g: &GeoTiff, step: f64, radius: usize, center: geo::Coord<f64>) -> DpcGrid {
        let value_at = |g: &GeoTiff, coord: geo::Coord<f64>| match g.get_value_at::<f32>(&coord, 0)
        {
            Some(v) if v > NODATA => v,
            _ => f32::NAN,
        };

        let cell_coord =
            |center: geo::Coord<f64>, step: f64, half_cells: usize, r: usize, c: usize| {
                geo::Coord {
                    x: center.x + (c as f64 - half_cells as f64) * step,
                    y: center.y + (half_cells as f64 - r as f64) * step,
                }
            };

        let n = 2 * radius + 1;
        let mut grid = Vec::with_capacity(n * n);
        for r in 0..n {
            for c in 0..n {
                grid.push(value_at(g, cell_coord(center, step, radius, r, c)));
            }
        }

        DpcGrid { grid }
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
}
