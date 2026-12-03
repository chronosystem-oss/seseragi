#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use seseragi::config::Config;
use seseragi::library::{self, Library, Residency};
use seseragi::net::LimitedListener;
use seseragi::reload;
use seseragi::server::{AppState, Limits, Options};
use tokio::sync::Notify;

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
    let limit = config.memory_limit.map(|b| b.0);

    if check {
        // Segment bytes are only needed for their hashes here.
        let (library, report) = Library::load(&plans, Residency::Lazy, None);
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
        let total: usize = library.videos.values().map(|v| v.segment_bytes()).sum();
        let residency = library::residency_for(&plans, limit);
        println!(
            "segments total {:.1} MiB: {}",
            total as f64 / 1048576.0,
            match residency {
                Residency::Prebuilt => "all prebuilt in memory",
                Residency::Lazy => "built on request, cached up to memory_limit",
            }
        );
        return Ok(if report.failed.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    let residency = library::residency_for(&plans, limit);
    let started = std::time::Instant::now();
    let (library, _) = Library::load(&plans, residency, None);
    let state = AppState::new(
        library,
        Options {
            client_hints: config.client_hints,
            metrics: config.metrics,
            memory_limit: limit,
            keep_replaced: Duration::from_secs_f64(config.keep_replaced_seconds),
        },
    );
    state.metrics.library_built(started.elapsed());
    let limits = Limits {
        max_concurrent_requests: config.max_concurrent_requests,
        request_timeout: Duration::from_secs_f64(config.request_timeout_seconds),
    };
    let config_path = path.to_path_buf();

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let tcp = tokio::net::TcpListener::bind(config.listen).await?;
        tracing::info!(
            addr = %tcp.local_addr()?,
            videos = state.library().videos.len(),
            ?residency,
            "listening"
        );
        let expiring = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                expiring.expire_retired();
            }
        });
        let trigger = Arc::new(Notify::new());
        tokio::spawn(reload::run(state.clone(), config_path.clone(), trigger.clone()));
        #[cfg(unix)]
        tokio::spawn(reload::on_sighup(trigger.clone()));
        if config.watch {
            let every = Duration::from_secs_f64(config.watch_interval_seconds);
            tokio::spawn(reload::watch(config_path, every, trigger));
        }
        let listener = LimitedListener::new(
            tcp,
            config.max_connections,
            Duration::from_secs_f64(config.idle_timeout_seconds),
        );
        let app = seseragi::server::router_with_limits(state, limits);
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
