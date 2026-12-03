#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod directory;
#[cfg(target_os = "linux")]
mod journal;
#[cfg(target_os = "linux")]
mod obmm;
#[cfg(target_os = "linux")]
mod provenance;
#[cfg(target_os = "linux")]
mod runtime;
#[cfg(target_os = "linux")]
mod sdk;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use anyhow::{bail, ensure, Context};
    use std::path::PathBuf;
    use std::sync::Arc;

    let mut arguments = std::env::args_os().skip(1);
    let usage =
        "agentenv-ub-provider <sdk|root|close|drain|finish|validate|inspect|status> <absolute config.json>";
    let action = arguments.next().context(usage)?;
    if action == "--help" || action == "-h" {
        println!("{usage}");
        return Ok(());
    }
    let path = PathBuf::from(arguments.next().context(usage)?);
    ensure!(arguments.next().is_none(), "{usage}");
    let cfg = Arc::new(config::Config::load(&path)?);
    match action.to_str() {
        Some("sdk") => runtime::serve_sdk(cfg),
        Some("root") => runtime::serve_root(cfg),
        Some("close") => runtime::close(&cfg),
        Some("drain") => runtime::drain(&cfg),
        Some("finish") => runtime::finish(&cfg),
        Some("validate") => {
            println!("validated UB shared lower configuration");
            Ok(())
        }
        Some("inspect") => {
            ensure!(
                unsafe { libc::geteuid() } == 0,
                "journal inspection requires root"
            );
            let root = cfg.device.state_dir.join("root.json");
            let directory = cfg
                .sdk
                .state_dir
                .parent()
                .context("SDK state parent missing")?
                .join(format!("directory-{}.json", cfg.run));
            let mut value = serde_json::Map::new();
            for (name, path) in [("root", root), ("directory", directory)] {
                if path.exists() {
                    value.insert(name.to_owned(), journal::inspect(&path)?);
                }
            }
            println!("{}", serde_json::Value::Object(value));
            Ok(())
        }
        Some("status") => {
            ensure!(unsafe { libc::geteuid() } == 0, "statistics require root");
            let root = control::find_root(&cfg, control::RootRequest::Stats)?
                .stats
                .context("root omitted statistics")?;
            let indices = root["sampleBindingIndices"]
                .as_array()
                .context("root omitted binding samples")?
                .iter()
                .map(|v| v.as_u64().context("invalid binding sample"))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let client = control::CoordinatorClient::new(
                &cfg.tls_client,
                cfg.run.clone(),
                cfg.image_tag().to_owned(),
            )?;
            let control::CoordReply::Stats { stats: directory } =
                client.call(control::CoordRequest::Stats { indices })?
            else {
                anyhow::bail!("directory omitted statistics")
            };
            println!("{}", serde_json::json!({"root":root,"directory":directory}));
            Ok(())
        }
        _ => bail!("{usage}"),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("the UB demand runtime needs Linux ARM64")
}
