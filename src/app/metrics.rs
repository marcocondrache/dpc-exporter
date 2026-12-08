//! Prometheus exporter for DPC hail products.
//!
//! Scrapes only read the state kept by `Exporter::run`; they never touch DPC.
//! Grafana does dashboards and alerting (e.g.
//! `dpc_hail_probability{scope="center"} > 0.5`).
//!
//! Data source: Radar-DPC (Dipartimento Protezione Civile), CC-BY-SA.

use std::fmt::Write;

use axum::Router;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::get;
use chrono::{DateTime, TimeDelta, Utc};

use crate::{
    app::AppState,
    exporter::{ExporterFrame, ExporterStatus},
};

/// Past this age, drop the values so alerts don't act on old weather. Leaves room
/// for DPC's publication delay, the refresh period and a few retries.
const MAX_SAMPLE_AGE: TimeDelta = TimeDelta::minutes(30);

pub fn router() -> Router<AppState> {
    Router::new().route("/metrics", get(handler))
}

async fn handler(State(state): State<AppState>) -> impl IntoResponse {
    let body = render(&state.exporter.status(), Utc::now());

    ([(CONTENT_TYPE, "text/plain; version=0.0.4")], body)
}

fn render(status: &ExporterStatus, now: DateTime<Utc>) -> String {
    let mut s = String::new();

    metric(
        &mut s,
        "dpc_up",
        "Whether the last refresh from DPC succeeded.",
        u8::from(status.up).into(),
    );

    let Some((refreshed_at, frame)) = &status.last else {
        return s;
    };

    metric(
        &mut s,
        "dpc_last_success_timestamp_seconds",
        "Unix time of the last successful refresh from DPC.",
        refreshed_at.timestamp(),
    );
    metric(
        &mut s,
        "dpc_frame_timestamp_seconds",
        "Unix time of the DPC sample.",
        frame.time.timestamp(),
    );

    if now - frame.time <= MAX_SAMPLE_AGE {
        render_frame(&mut s, frame);
    }

    s
}

fn render_frame(s: &mut String, frame: &ExporterFrame) {
    gauge(
        s,
        "dpc_hail_probability",
        "Probability of hail (0-1), DPC POH.",
        frame.poh.center(),
        frame.poh.max(),
    );
    gauge(
        s,
        "dpc_reflectivity_dbz",
        "Column-maximum reflectivity (dBZ), DPC VMI.",
        frame.vmi.center(),
        frame.vmi.max(),
    );
    gauge(
        s,
        "dpc_vil_kgm2",
        "Vertically integrated liquid (kg/m^2), DPC VIL.",
        frame.vil.center(),
        frame.vil.max(),
    );
    gauge(
        s,
        "dpc_rain_intensity_mmh",
        "Surface rainfall intensity (mm/h), DPC SRI.",
        frame.sri.center(),
        frame.sri.max(),
    );
    gauge(
        s,
        "dpc_echo_top_meters",
        "Echo top height (m), DPC ETM.",
        frame.etm.center(),
        frame.etm.max(),
    );
}

fn metric(s: &mut String, name: &str, help: &str, value: i64) {
    let _ = writeln!(s, "# HELP {name} {help}");
    let _ = writeln!(s, "# TYPE {name} gauge");
    let _ = writeln!(s, "{name} {value}");
}

fn gauge(s: &mut String, name: &str, help: &str, center: f32, area: f32) {
    let _ = writeln!(s, "# HELP {name} {help}");
    let _ = writeln!(s, "# TYPE {name} gauge");
    let _ = writeln!(s, "{name}{{scope=\"center\"}} {center}");
    let _ = writeln!(s, "{name}{{scope=\"area\"}} {area}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dpc::DpcGrid;

    fn status(up: bool, time: DateTime<Utc>) -> ExporterStatus {
        let grid = DpcGrid::from(vec![0.5]);

        ExporterStatus {
            up,
            last: Some((
                time,
                ExporterFrame {
                    time,
                    poh: grid.clone(),
                    vmi: grid.clone(),
                    vil: grid.clone(),
                    sri: grid.clone(),
                    etm: grid,
                },
            )),
        }
    }

    #[test]
    fn reports_down_before_the_first_refresh() {
        let body = render(&ExporterStatus::default(), Utc::now());

        assert!(body.contains("\ndpc_up 0\n"));
        assert!(!body.contains("timestamp_seconds"));
        assert!(!body.contains("dpc_hail_probability"));
    }

    #[test]
    fn keeps_recent_values_when_a_refresh_fails() {
        let now = Utc::now();
        let body = render(&status(false, now - MAX_SAMPLE_AGE), now);

        assert!(body.contains("\ndpc_up 0\n"));
        assert!(body.contains("\ndpc_hail_probability{scope=\"center\"} 0.5\n"));
    }

    #[test]
    fn drops_stale_values_even_when_refreshes_succeed() {
        let now = Utc::now();
        let time = now - MAX_SAMPLE_AGE - TimeDelta::seconds(1);
        let body = render(&status(true, time), now);

        assert!(body.contains("\ndpc_up 1\n"));
        assert!(body.contains(&format!(
            "\ndpc_frame_timestamp_seconds {}\n",
            time.timestamp()
        )));
        assert!(!body.contains("scope="));
    }
}
