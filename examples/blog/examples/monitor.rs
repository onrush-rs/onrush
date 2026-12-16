//! Run with `cargo run -p blog --example monitor`. All probes are synthetic.
use onrush::{
    data::{Dataset, Kind},
    prelude::*,
};

#[tokio::main]
async fn main() -> Result<()> {
    // The probe runs in app code. A missing measurement differs from zero.
    let mut probes = Dataset::new(
        "Service checks",
        [
            ("host", Kind::Text),
            ("reachable", Kind::Bool),
            ("latency_ms", Kind::Float),
            ("region", Kind::Text),
        ],
    )?;
    for (host, region, latency) in [
        ("api-1", "east", Some(12.5)),
        ("api-2", "west", None),
        ("api-3", "east", Some(15.0)),
    ] {
        probes.push([
            host.into(),
            latency.is_some().into(),
            latency.into(),
            region.into(),
        ])?;
    }
    assert!(probes.table().contains("<td>—</td>"));
    assert_eq!(probes.rows()[1][1], false);
    assert!(probes.rows()[1][2].is_null());

    #[cfg(feature = "duckdb-linked")]
    {
        let offline = onrush::analytics::query(
            &probes,
            "SELECT host FROM dataset WHERE NOT reachable AND latency_ms IS NULL",
        )
        .await?;
        assert_eq!(offline.csv(), b"host\r\napi-2\r\n");
        eprintln!("{}", offline.table());
    }
    print!("{}", String::from_utf8(probes.csv()).unwrap());
    Ok(())
}
