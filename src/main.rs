#![recursion_limit = "512"]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use {
    crate::prelude::*,
    rocket::Rocket,
    serde_json_inner as _, // `preserve_order` feature required to correctly render progression spoilers
    sqlx::{
        ConnectOptions as _,
        postgres::{PgConnectOptions, PgPoolOptions},
    },
    std::env,
};
#[cfg(unix)]
use {
    crate::{racetime_bot::SeedRollUpdate, unix_socket::ClientMessage as Subcommand},
    mhstatus::PrepareStopUpdate,
    openssl as _, // `vendored` feature required to fix release build
    tokio::{
        io::{AsyncWriteExt as _, stdout},
        net::UnixStream,
    },
};

mod admin;
mod api;
mod async_race;
mod auth;
mod avianart;
mod cal;
mod challonge;
mod config;
mod deadline_notifications;
mod discord_bot;
mod discord_role_manager;
mod discord_scheduled_events;
mod draft;
mod event;
mod favicon;
mod form;
mod game;
mod games;
mod hash_icon;
mod hash_icon_db;
#[macro_use]
mod http;
mod hth_info;
mod id;
mod lang;
mod legal;
#[macro_use]
mod macros;
mod mmr_web;
mod twwr_web;
mod zsr_web;
mod mw;
mod notification;
mod ootr_legacy;
mod ootr_web;
mod prelude;
mod racetime_bot;
mod seed;
mod series;
mod sheets;
mod speedgaming_export;
mod startgg;
mod team;
mod time;
mod timezone;
#[cfg(unix)]
mod unix_socket;
mod user;
mod volunteer_pings;
mod volunteer_requests;
mod weekly;
mod zsr_export;

include!(concat!(env!("OUT_DIR"), "/version.rs"));

#[allow(unused)] // variants only constructed under conditional compilation
#[derive(Default, Clone, Copy)]
enum Environment {
    #[cfg_attr(
        any(
            feature = "production",
            not(any(feature = "dev", feature = "local", debug_assertions))
        ),
        default
    )]
    Production,
    #[cfg_attr(
        any(
            feature = "dev",
            all(debug_assertions, not(feature = "production"), not(feature = "local"))
        ),
        default
    )]
    Dev,
    #[cfg_attr(feature = "local", default)]
    Local,
}

impl Environment {
    fn is_dev(&self) -> bool {
        match self {
            Self::Production => false,
            Self::Dev => true,
            Self::Local => true,
        }
    }

    fn racetime_host(&self) -> &'static str {
        if self.is_dev() {
            "rtdev.zsr.gg"
        } else {
            "racetime.gg"
        }
    }

    fn base_uri(&self) -> rocket::http::uri::Absolute<'static> {
        match self {
            Self::Production => uri!("https://hyruletownhall.com"),
            Self::Dev => uri!("https://hthdev.zsr.gg"),
            Self::Local => uri!("http://localhost:24814"),
        }
    }
}

fn racetime_host() -> &'static str {
    Environment::default().racetime_host()
}

fn base_uri() -> rocket::http::uri::Absolute<'static> {
    Environment::default().base_uri()
}

fn parse_port(arg: &str) -> Result<u16, std::num::ParseIntError> {
    match arg {
        "production" => Ok(24812),
        "dev" => Ok(24814),
        _ => arg.parse(),
    }
}

#[cfg(not(unix))]
#[derive(clap::Subcommand)]
enum Subcommand {}

#[derive(clap::Parser)]
#[clap(version = CLAP_VERSION)]
struct Args {
    #[clap(long, value_parser = parse_port)]
    port: Option<u16>,
    #[clap(subcommand)]
    subcommand: Option<Subcommand>,
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    AutoImport(#[from] cal::AutoImportError),
    #[error(transparent)]
    Base64(#[from] base64::DecodeError),
    #[error(transparent)]
    Config(#[from] config::Error),
    #[cfg(unix)]
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Racetime(#[from] racetime_bot::MainError),
    #[cfg(unix)]
    #[error(transparent)]
    Read(#[from] async_proto::ReadError),
    #[error(transparent)]
    Reqwest(#[from] reqwest::Error),
    #[error(transparent)]
    Rocket(#[from] rocket::Error),
    #[error(transparent)]
    Serenity(#[from] serenity::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    SpeedGamingExport(#[from] speedgaming_export::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[error(transparent)]
    VolunteerRequests(#[from] volunteer_requests::Error),
    #[cfg(unix)]
    #[error(transparent)]
    Wheel(#[from] wheel::Error),
    #[error(transparent)]
    DeadlineNotifications(#[from] deadline_notifications::Error),
    #[error(transparent)]
    ZsrExport(#[from] zsr_export::Error),
    #[cfg(unix)]
    #[error(transparent)]
    Write(#[from] async_proto::WriteError),
}

#[wheel::main(rocket)]
async fn main(Args { port, subcommand }: Args) -> Result<(), Error> {
    // Initialize logging to systemd journal via stderr
    env_logger::Builder::from_default_env()
        .filter_level(log::LevelFilter::Info)
        .init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    if let Some(subcommand) = subcommand {
        #[cfg(unix)]
        let mut sock = UnixStream::connect(unix_socket::path()).await?;
        #[cfg(unix)]
        subcommand.write(&mut sock).await?;
        match subcommand {
            #[cfg(unix)]
            Subcommand::CleanupRoles { .. } => {
                u8::read(&mut sock).await?;
            }
            #[cfg(unix)]
            Subcommand::PrepareStop {
                async_proto: false, ..
            } => {
                while let Some(update) = Option::<PrepareStopUpdate>::read(&mut sock).await? {
                    println!(
                        "{} preparing to stop HTH: {update}",
                        Utc::now().format("%Y-%m-%d %H:%M:%S")
                    );
                }
                println!(
                    "{} preparing to stop HTH: done",
                    Utc::now().format("%Y-%m-%d %H:%M:%S")
                );
            }
            #[cfg(unix)]
            Subcommand::PrepareStop {
                async_proto: true, ..
            } => {
                let mut stdout = stdout();
                while let Some(update) = Option::<PrepareStopUpdate>::read(&mut sock).await? {
                    update.write(&mut stdout).await?;
                    stdout.flush().await?;
                }
            }
            #[cfg(unix)]
            Subcommand::Roll { .. } | Subcommand::RollRsl { .. } | Subcommand::Seed { .. } => {
                while let Some(update) = Option::<SeedRollUpdate>::read(&mut sock).await? {
                    println!("{} {update:#?}", Utc::now().format("%Y-%m-%d %H:%M:%S"));
                }
            }
            #[cfg(unix)]
            Subcommand::UpdateRegionalVc { .. } => {
                println!(
                    "{} HTH: updating regional voice chat",
                    Utc::now().format("%Y-%m-%d %H:%M:%S")
                );
                u8::read(&mut sock).await?;
                println!(
                    "{} HTH: done updating regional voice chat",
                    Utc::now().format("%Y-%m-%d %H:%M:%S")
                );
            }
        }
    } else {
        let default_panic_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log::error!("Thread panic: {:?}", info);
            default_panic_hook(info)
        }));
        let config = Config::load().await?;
        speedgaming_export::lifecycle::initialize(config.speedgaming.as_ref())?;
        let http_client = reqwest::Client::builder()
            .user_agent(concat!(
                "HyruleTownHall/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/TreZc0/hyrule-town-hall)"
            ))
            .timeout(Duration::from_secs(30))
            .use_rustls_tls()
            .hickory_dns(true)
            .https_only(true)
            .build()?;
        let insecure_http_client = reqwest::Client::builder()
            .user_agent(concat!(
                "HyruleTownHall/",
                env!("CARGO_PKG_VERSION"),
                " (https://github.com/TreZc0/hyrule-town-hall)"
            ))
            .timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(true) // https://discord.com/channels/274180765816848384/1012773802201071736/1372836620822122526
            .use_rustls_tls()
            .hickory_dns(true)
            .build()?;
        let discord_builder = serenity_utils::builder(config.discord.bot_token.clone()).await?;

        // Check for DATABASE_URL environment variable in dev mode only
        let mut db_options = if Environment::default().is_dev() {
            if let Ok(database_url) = env::var("DATABASE_URL") {
                // Use DATABASE_URL for dedicated authentication (dev mode only)
                database_url
                    .parse::<PgConnectOptions>()?
                    .application_name("midos-house")
                    .log_slow_statements(log::LevelFilter::Warn, Duration::from_secs(10))
            } else {
                // Default to peer authentication in dev
                PgConnectOptions::default()
                    .username("mido")
                    .database("fados_house")
                    .application_name("midos-house")
                    .log_slow_statements(log::LevelFilter::Warn, Duration::from_secs(10))
            }
        } else {
            // Production always uses peer authentication by default
            PgConnectOptions::default()
                .username("mido")
                .database("midos_house")
                .application_name("midos-house")
                .log_slow_statements(log::LevelFilter::Warn, Duration::from_secs(10))
        };

        // Override with config if provided (takes precedence over both DATABASE_URL and defaults)
        if let Some(ref db_config) = config.database {
            if let Some(ref host) = db_config.host {
                db_options = db_options.host(host);
            }
            if let Some(port) = db_config.port {
                db_options = db_options.port(port);
            }
            if let Some(ref username) = db_config.username {
                db_options = db_options.username(username);
            }
            if let Some(ref password) = db_config.password {
                db_options = db_options.password(password);
            }
            if let Some(ref database) = db_config.database {
                db_options = db_options.database(database);
            }
        }

        let db_pool = PgPoolOptions::default()
            .max_connections(50)
            .connect_with(db_options)
            .await?;
        let seed_metadata = Arc::default();
        let practice_seeds: event::PracticeSeeds = Arc::default();
        let race_import_jobs: cal::RaceImportJobs =
            Arc::new(tokio::sync::RwLock::new(HashMap::default()));
        let ootr_api_client = Arc::new(ootr_legacy::ApiClient::new(
            http_client.clone(),
            config.ootr_api_key.clone(),
            config.ootr_api_key_encryption.clone(),
        ));
        let rocket_builder = http::rocket(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            http_client.clone(),
            config.clone(),
            port.unwrap_or_else(|| {
                if Environment::default().is_dev() {
                    24814
                } else {
                    24812
                }
            }),
            Arc::clone(&seed_metadata),
            ootr_api_client.clone(),
        )
        .await?;
        let new_room_lock = Arc::default();
        let race_import_lock = Arc::default();
        let clean_shutdown = Arc::default();
        // Create a default racetime config for fallback (will be overridden by database-driven credentials)
        let racetime_config = config::ConfigRaceTime {
            client_id: String::new(),
            client_secret: String::new(),
        };
        let global_state = Arc::new(
            racetime_bot::GlobalState::new(
                Arc::clone(&new_room_lock),
                Arc::clone(&race_import_lock),
                racetime_config,
                db_pool.clone(),
                http_client.clone(),
                insecure_http_client,
                config.league_api_key.clone(),
                config.startgg.clone(),
                ootr_api_client,
                discord_builder.ctx_fut.clone(),
                Arc::clone(&clean_shutdown),
                seed_metadata,
                config.avianart_api_key.clone(),
                config.mmr_api_key.clone(),
                config.twwr_api_key.clone(),
                Some(config.ootr_api_key.clone()),
            )
            .await,
        );
        let rocket = rocket_builder
            .manage(Arc::clone(&global_state))
            .manage(Arc::clone(&practice_seeds))
            .manage(Arc::clone(&race_import_jobs))
            .ignite()
            .await?;
        let discord_builder = discord_bot::configure_builder(
            discord_builder,
            global_state.clone(),
            db_pool.clone(),
            http_client.clone(),
            config.clone(),
            Arc::clone(&new_room_lock),
            Arc::clone(&clean_shutdown),
            rocket.shutdown(),
        );
        #[cfg(unix)]
        let unix_listener =
            unix_socket::listen(rocket.shutdown(), clean_shutdown, global_state.clone());
        let racetime_task = tokio::spawn(racetime_bot::main(
            config.clone(),
            rocket.shutdown(),
            global_state,
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::from(e)),
        });
        let import_task = tokio::spawn(cal::auto_import_races(
            db_pool.clone(),
            http_client.clone(),
            config,
            rocket.shutdown(),
            discord_builder.ctx_fut.clone(),
            new_room_lock,
            race_import_lock,
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::Task(e)),
        });
        let volunteer_request_task = tokio::spawn(volunteer_request_manager(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let pooled_qualifier_task = tokio::spawn(pooled_qualifier_manager(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let async_race_task = tokio::spawn(async_race_manager(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            http_client.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let racetime_room_status_task = tokio::spawn(weekly_racetime_room_status_manager(
            db_pool.clone(),
            http_client.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let zsr_export_task = tokio::spawn(zsr_export_manager(
            db_pool.clone(),
            http_client.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let speedgaming_export_task = tokio::spawn(speedgaming_export_manager(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            http_client,
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(Error::Task(e)),
        });
        let weekly_race_task =
            tokio::spawn(weekly_race_manager(db_pool.clone(), rocket.shutdown())).map(|res| {
                match res {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(Error::Task(e)),
                }
            });
        let deadline_task = tokio::spawn(deadline_notifications::deadline_notification_manager(
            db_pool.clone(),
            discord_builder.ctx_fut.clone(),
            rocket.shutdown(),
        ))
        .map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::Task(e)),
        });
        let rocket_task = tokio::spawn(rocket.launch()).map(|res| match res {
            Ok(Ok(Rocket { .. })) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::from(e)),
        });
        let discord_task = tokio::spawn(discord_builder.run()).map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::from(e)),
        });
        #[cfg(unix)]
        let unix_socket_task = tokio::spawn(unix_listener).map(|res| match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::from(e)),
            Err(e) => Err(Error::from(e)),
        });
        #[cfg(not(unix))]
        let unix_socket_task = future::ok(());
        let ((), (), (), (), (), (), (), (), (), (), (), (), ()) = tokio::try_join!(
            pooled_qualifier_task,
            discord_task,
            import_task,
            racetime_task,
            async_race_task,
            racetime_room_status_task,
            volunteer_request_task,
            zsr_export_task,
            speedgaming_export_task,
            weekly_race_task,
            deadline_task,
            rocket_task,
            unix_socket_task
        )?;
    }
    Ok(())
}

async fn pooled_qualifier_manager(
    pool: PgPool,
    ctx: RwFuture<DiscordCtx>,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let ctx = ctx.read().await;
                if let Err(error) = async_race::AsyncRaceManager::reconcile_pooled(&pool, &ctx).await {
                    eprintln!("pooled qualifier reconciliation failed: {error}");
                }
            }
            _ = shutdown.clone() => break,
        }
    }
    Ok(())
}

/// Background task for managing async races
async fn async_race_manager(
    db_pool: PgPool,
    discord_ctx: RwFuture<DiscordCtx>,
    http_client: reqwest::Client,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(60)); // Check every minute

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let discord_ctx = discord_ctx.read().await;
                if let Err(error) = async_race::AsyncRaceManager::create_async_threads(&db_pool, &discord_ctx, &http_client).await {
                    log::error!("async thread setup failed: {error}");
                }
                let state = discord_ctx.data.read().await.get::<racetime_bot::GlobalState>().cloned();
                if let Some(state) = state {
                    if let Err(error) = state.mmr_api_client.unlock_finished(&db_pool).await {
                        log::error!("MMR spoiler release failed: {error}");
                    }
                    if let Err(error) = state.twwr_api_client.unlock_finished(&db_pool).await {
                        log::error!("TWWR spoiler release failed: {error}");
                    }
                    if let Err(error) = state.ootr_web_client.unlock_finished(&db_pool).await {
                        log::error!("OoTR spoiler release failed: {error}");
                    }
                }
            }
            _ = shutdown.clone() => break,
        }
    }

    Ok(())
}

async fn weekly_racetime_room_status_manager(
    db_pool: PgPool,
    http_client: reqwest::Client,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = interval.tick() => {
                if let Err(error) = cal::reconcile_weekly_racetime_room_statuses(&db_pool, &http_client).await {
                    log::error!("failed to reconcile weekly racetime room statuses: {error}");
                }
            }
            _ = shutdown.clone() => break,
        }
    }
    Ok(())
}

/// Background task for posting volunteer request announcements
async fn volunteer_request_manager(
    db_pool: PgPool,
    discord_ctx: RwFuture<DiscordCtx>,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(3 * 60)); // Check every 3 minutes
    let http_client = reqwest::Client::new();
    let mut mode_refresh_after = i64::MIN;

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let discord_ctx = discord_ctx.read().await;
                if let Err(e) = volunteer_requests::check_and_post_volunteer_requests(&db_pool, &discord_ctx).await {
                    eprintln!("Error checking volunteer requests: {}", e);
                }
                if let Err(error) = discord_scheduled_events::reconcile_mode_descriptions(
                    &db_pool, &discord_ctx, &http_client, &mut mode_refresh_after,
                ).await {
                    log::warn!("Could not reconcile Discord event modes: {error}");
                }
                if let Err(e) = volunteer_pings::check_and_send_volunteer_pings(&db_pool, &discord_ctx).await {
                    eprintln!("Error sending volunteer pings: {}", e);
                }
                if let Err(e) = volunteer_pings::delete_stale_ping_messages(&db_pool, &discord_ctx).await {
                    eprintln!("Error deleting stale ping messages: {}", e);
                }
            }
            _ = shutdown.clone() => break,
        }
    }

    Ok(())
}

/// Background task for syncing ZSR restream exports
async fn zsr_export_manager(
    db_pool: PgPool,
    http_client: reqwest::Client,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(10 * 60)); // Check every 10 minutes

    loop {
        tokio::select! {
            _ = interval.tick() => {
                if let Err(e) = zsr_export::check_and_sync_all_exports(&db_pool, &http_client).await {
                    eprintln!("Error syncing ZSR exports: {}", e);
                }
            }
            _ = shutdown.clone() => break,
        }
    }

    Ok(())
}

/// Background task for exporting races and volunteer requests to SpeedGaming.
async fn speedgaming_export_manager(
    db_pool: PgPool,
    discord_ctx: RwFuture<DiscordCtx>,
    http_client: reqwest::Client,
    shutdown: rocket::Shutdown,
) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(5 * 60));
    let mut listener = sqlx::postgres::PgListener::connect_with(&db_pool).await?;
    listener.listen("speedgaming_sync").await?;

    loop {
        tokio::select! {
            notification = listener.recv() => {
                if let Err(error) = notification {
                    eprintln!("SpeedGaming notification listener: {error}");
                    sleep(Duration::from_secs(5)).await;
                } else {
                    speedgaming_export::schedule_sync(db_pool.clone(), http_client.clone());
                }
            }
            _ = speedgaming_export::SYNC_NOTIFY.notified() => {
                if let Err(error) = speedgaming_export::sync_pending(&db_pool, &http_client).await {
                    eprintln!("SpeedGaming synchronization: {error}");
                }
            }
            _ = interval.tick() => {
                if let Err(error) = speedgaming_export::check_and_sync_all_exports(&db_pool, &http_client, &discord_ctx).await {
                    eprintln!("Error syncing SpeedGaming exports: {error}");
                }
            }
            _ = shutdown.clone() => break,
        }
    }

    Ok(())
}

/// Background task for proactively creating weekly races so that the
/// room-opening loop (`create_rooms`) can find them even if no page has
/// been visited.
async fn weekly_race_manager(db_pool: PgPool, shutdown: rocket::Shutdown) -> Result<(), Error> {
    let mut interval = tokio::time::interval(Duration::from_secs(5 * 60)); // Check every 5 minutes

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let now = Utc::now();
                let rows = match sqlx::query!(
                    r#"SELECT DISTINCT series, event FROM weekly_schedules WHERE active"#
                )
                .fetch_all(&db_pool)
                .await {
                    Ok(rows) => rows,
                    Err(e) => {
                        eprintln!("Error querying weekly schedules: {e}");
                        continue;
                    }
                };
                match db_pool.begin().await {
                    Ok(mut transaction) => {
                        match cal::auto_ignore_past_custom_races(&mut transaction, now).await {
                            Ok(()) => {
                                if let Err(e) = transaction.commit().await {
                                    eprintln!("Error committing auto-ignore for custom races: {e}");
                                }
                            }
                            Err(e) => eprintln!("Error auto-ignoring past custom races: {e}"),
                        }
                    }
                    Err(e) => eprintln!("Error starting transaction for auto-ignore custom races: {e}"),
                }
                for row in rows {
                    let series: Series = match row.series.parse() {
                        Ok(s) => s,
                        Err(()) => {
                            eprintln!("Error parsing series '{}' from weekly_schedules", row.series);
                            continue;
                        }
                    };
                    let mut ai_transaction = match db_pool.begin().await {
                        Ok(t) => t,
                        Err(e) => {
                            eprintln!("Error starting transaction for auto-ignore weekly races: {e}");
                            continue;
                        }
                    };
                    match cal::auto_ignore_past_weekly_races(&mut ai_transaction, series, &row.event, now).await {
                        Ok(()) => {
                            if let Err(e) = ai_transaction.commit().await {
                                eprintln!("Error committing auto-ignore for {}/{}: {e}", series.slug(), row.event);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error auto-ignoring past weekly races for {}/{}: {e}", series.slug(), row.event);
                        }
                    }
                    let mut transaction = match db_pool.begin().await {
                        Ok(t) => t,
                        Err(e) => {
                            eprintln!("Error starting transaction for weekly races: {e}");
                            continue;
                        }
                    };
                    match cal::ensure_weekly_races(&mut transaction, series, &row.event, now).await {
                        Ok(_) => {
                            if let Err(e) = transaction.commit().await {
                                eprintln!("Error committing weekly races for {}/{}: {e}", series.slug(), row.event);
                            }
                        }
                        Err(e) => {
                            eprintln!("Error ensuring weekly races for {}/{}: {e}", series.slug(), row.event);
                        }
                    }
                }
            }
            _ = shutdown.clone() => break,
        }
    }

    Ok(())
}
