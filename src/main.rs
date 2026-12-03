#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use seseragi::config::Config;
use seseragi::library::Library;

const USAGE: &str = "usage: seseragi [--check] <config.toml>\n\n  --check   load and validate every video, print a summary and exit";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,mp4_atom=error")),
        )
        .init();

    let mut check = false;
    let mut config = None;
    for arg in std::env::args_os().skip(1) {
        match arg.to_str() {
            Some("--check") => check = true,
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Some("-V" | "--version") => {
                println!("seseragi {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ if config.is_none() => config = Some(PathBuf::from(arg)),
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let Some(config) = config else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };

    match run(&config, check) {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(path: &std::path::Path, check: bool) -> anyhow::Result<ExitCode> {
    let (config, plans) = Config::from_file(path)?;
    let library = Library::load(&plans);
    let failed = plans.len() - library.videos.len();

    if check {
        for plan in &plans {
            let Some(v) = library.videos.get(&plan.id) else {
                continue;
            };
            for r in &v.renditions {
                println!(
                    "{}/{}\t{}x{}\t{} fps\t{}\t{} segments\tavg {} kbit/s\tpeak {} kbit/s",
                    v.id,
                    r.name,
                    r.width,
                    r.height,
                    r.frame_rate,
                    r.codecs,
                    r.segments.len(),
                    r.average_bandwidth / 1000,
                    r.bandwidth / 1000
                );
            }
        }
        return Ok(if failed == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(config.listen).await?;
        tracing::info!(addr = %listener.local_addr()?, videos = library.videos.len(), "listening");
        let app = seseragi::server::router(Arc::new(library));
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown())
            .await?;
        Ok(ExitCode::SUCCESS)
    })
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = term => {},
    }
    tracing::info!("shutting down");
}
