use std::{
    convert::Infallible,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use chrono::{DateTime, Utc};

use crate::dpc::{DpcClient, DpcProduct, DpcSample, Region};

/// DPC publishes a new sample every 5 minutes.
const REFRESH_PERIOD: Duration = Duration::from_secs(300);
const RETRY_PERIOD: Duration = Duration::from_secs(60);

pub struct ExporterFrame {
    pub time: DateTime<Utc>,
    pub poh: DpcSample,
    pub vmi: DpcSample,
    pub vil: DpcSample,
    pub sri: DpcSample,
    pub etm: DpcSample,
}

#[derive(Default)]
pub struct ExporterStatus {
    /// Whether the last refresh succeeded.
    pub up: bool,
    /// The last frame fetched, and when.
    pub last: Option<(DateTime<Utc>, ExporterFrame)>,
}

pub struct Exporter {
    dpc: DpcClient,
    region: Region,
    status: Mutex<ExporterStatus>,
}

impl Exporter {
    pub fn new(dpc: DpcClient, region: Region) -> Self {
        Self {
            dpc,
            region,
            status: Mutex::default(),
        }
    }

    pub fn status(&self) -> MutexGuard<'_, ExporterStatus> {
        self.status.lock().unwrap()
    }

    /// Keeps the status up to date with DPC.
    pub async fn run(&self) -> Infallible {
        loop {
            let delay = match self.fetch().await {
                Ok(frame) => {
                    tracing::info!(time = %frame.time, "refreshed DPC frame");
                    *self.status() = ExporterStatus {
                        up: true,
                        last: Some((Utc::now(), frame)),
                    };
                    REFRESH_PERIOD
                }
                Err(e) => {
                    tracing::warn!(error = format!("{e:#}"), "fetching DPC frame");
                    self.status().up = false;
                    RETRY_PERIOD
                }
            };

            tokio::time::sleep(delay).await;
        }
    }

    async fn fetch(&self) -> anyhow::Result<ExporterFrame> {
        let (poh, vmi, vil, sri, etm) = tokio::try_join!(
            self.dpc
                .fetch_latest_at(DpcProduct::ProbabilityOfHail, self.region),
            self.dpc
                .fetch_latest_at(DpcProduct::VerticalMaximumIntensity, self.region),
            self.dpc
                .fetch_latest_at(DpcProduct::VerticallyIntegratedLiquid, self.region),
            self.dpc
                .fetch_latest_at(DpcProduct::SurfaceRainfallIntensity, self.region),
            self.dpc
                .fetch_latest_at(DpcProduct::EchoTopMap, self.region),
        )?;

        Ok(ExporterFrame {
            time: poh.0,
            poh: poh.1,
            vmi: vmi.1,
            vil: vil.1,
            sri: sri.1,
            etm: etm.1,
        })
    }
}
