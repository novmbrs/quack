//! The startup sequence (§17.5 steps 3–10).

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use quack_bot::{CommandMentions, DiscordResponder};
use quack_db::jobs::{Runner, RunnerConfig, ensure_housekeeping};
use quack_db::notify::Listener;
use quack_db::{Db, Fence};
use quack_discord::cache::{GuildCache, MemberCache};
use quack_discord::commands::{Scope, definitions, ops_definitions, sync};
use quack_discord::facts::Facts;
use quack_discord::gateway::{Gateway, check_shards};
use quack_discord::{ClientConfig, DiscordClient, Outcome};
use quack_engine::Engine;
use quack_engine::gauges::Gauges;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::ready::{self, GatewaySource, Readiness};
use super::{DiscordMode, LOAD_WAIT, Options, ServeError, listen};
use crate::compose::App;
use crate::config::Config;
use crate::port::DiscordPort;
use crate::wiring::Modules;

/// How often a held-elsewhere fence is tried again.
const FENCE_RETRY: Duration = Duration::from_secs(5);

/// What startup leaves running.
pub(super) struct Started {
    pub(super) db: Db,
    pub(super) client: DiscordClient,
    pub(super) runner: Option<Runner>,
    pub(super) tasks: Vec<JoinHandle<()>>,
    pub(super) fence: Arc<Mutex<Option<Fence>>>,
    pub(super) fence_lost: CancellationToken,
    pub(super) gateway_lost: CancellationToken,
    pub(super) modules: Arc<Modules>,
    pub(super) ops: Option<quack_ops::Ops>,
}

fn failed(what: &'static str) -> impl FnOnce(quack_db::DbError) -> ServeError {
    move |error| ServeError::Startup(format!("{what}: {error}"))
}

/// Step 3: connect, migrate or verify. Returns how many migrations it
/// applied.
async fn database(
    config: &Config,
    options: &Options,
    ready: &Readiness,
) -> Result<(Db, usize), ServeError> {
    let db = Db::connect(
        config.database_url.expose(),
        config.database_max_connections,
    )
    .await
    .map_err(failed("couldn't connect to the database"))?;
    let mut migrations = 0;
    if options.migrate {
        let applied = quack_db::migrate(&db)
            .await
            .map_err(failed("couldn't apply migrations"))?;
        tracing::info!(count = applied.len(), "applied migrations");
        migrations = applied.len();
    }
    match quack_db::verify_migrations(&db).await {
        Ok(Ok(())) => Readiness::set(&ready.migrations, true),
        Ok(Err(mismatch)) => {
            return Err(ServeError::Startup(format!(
                "the database's migrations don't match this build ({mismatch:?}); run `quack migrate` or start with --migrate"
            )));
        }
        Err(error) => return Err(failed("couldn't check migrations")(error)),
    }
    Ok((db, migrations))
}

/// Step 4: the singleton fence, retried every 5 s while another process
/// holds it; then [`watch_fence`].
async fn fence(
    db: &Db,
    ready: &Readiness,
    client: &DiscordClient,
    stop: &CancellationToken,
) -> Result<(Arc<Mutex<Option<Fence>>>, CancellationToken, JoinHandle<()>), ServeError> {
    let held = loop {
        match Fence::try_acquire(db.connect_options()).await {
            Ok(Some(fence)) => break fence,
            Ok(None) => {
                tracing::info!("another Quack holds the database lock; waiting for it to stop");
            }
            Err(error) => tracing::warn!(%error, "couldn't try the database lock"),
        }
        tokio::select! {
            () = stop.cancelled() => return Err(ServeError::Startup("stopped while waiting for the database lock".to_owned())),
            () = tokio::time::sleep(FENCE_RETRY) => {}
        }
    };
    Readiness::set(&ready.fence, true);
    let fence = Arc::new(Mutex::new(Some(held)));
    let lost = CancellationToken::new();
    let watch = watch_fence(
        Arc::clone(&fence),
        client.clone(),
        stop.clone(),
        lost.clone(),
    );
    Ok((fence, lost, watch))
}

/// Watches the held fence from the moment it is acquired (startup
/// included). Losing it closes the Discord client to new calls at once,
/// before anything else, so no path of this process starts a Discord call
/// a replacement might also make; then it cancels `lost` and `stop`.
fn watch_fence(
    fence: Arc<Mutex<Option<Fence>>>,
    client: DiscordClient,
    stop: CancellationToken,
    lost: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut guard = fence.lock().await;
        let Some(held) = guard.as_mut() else { return };
        tokio::select! {
            () = stop.cancelled() => {}
            () = held.lost() => {
                client.close();
                tracing::error!("lost the database lock");
                lost.cancel();
                stop.cancel();
            }
        }
    })
}

/// The REST client (built before the fence so losing the fence can close
/// it; building it calls nothing).
fn client(config: &Config, options: &Options) -> Result<DiscordClient, ServeError> {
    let discord = config.discord.as_ref().ok_or_else(|| {
        ServeError::Startup("the Discord token and application id are required".to_owned())
    })?;
    let mut client_config = ClientConfig::new(discord.token.expose(), discord.application_id);
    if let DiscordMode::Off { api_base } = &options.discord {
        client_config.api_base.clone_from(api_base);
    }
    DiscordClient::new(&client_config)
        .map_err(|e| ServeError::Startup(format!("couldn't build the Discord client: {e}")))
}

/// Step 6: with Discord connected, the token and shard checks.
async fn rest(client: &DiscordClient, options: &Options) -> Result<(), ServeError> {
    if options.discord == DiscordMode::Connect {
        match client.current_user().await {
            Outcome::Done(me) => tracing::info!(account = me.id.get(), "signed in to Discord"),
            other => {
                return Err(ServeError::Startup(format!(
                    "Discord didn't accept QUACK_DISCORD_TOKEN ({})",
                    match other {
                        Outcome::Refused(r) => r.machine_code(),
                        _ => "no answer".to_owned(),
                    }
                )));
            }
        }
        check_shards(client)
            .await
            .map_err(|e| ServeError::Startup(e.to_string()))?;
    }
    Ok(())
}

/// Step 7 (and `quack commands sync`): command sync (§11.2), then `/ops`
/// in the ops server (step 6; its failure only warns).
pub async fn sync_commands(
    config: &Config,
    client: &DiscordClient,
) -> Result<quack_text::CommandIds, ServeError> {
    let scope = config.dev_guild_id.map_or(Scope::Global, Scope::Guild);
    let ops_guild = config.ops.as_ref().map(|o| o.guild);
    let mut commands = definitions();
    if ops_guild.is_some() && ops_guild == config.dev_guild_id {
        commands.extend(ops_definitions());
    }
    let report = sync(client, scope, &commands)
        .await
        .map_err(|e| ServeError::Startup(format!("couldn't register the slash commands: {e}")))?;
    tracing::info!(changed = report.changed, "slash commands are registered");
    if let Some(guild) = ops_guild.filter(|g| Some(*g) != config.dev_guild_id) {
        match sync(client, Scope::Guild(guild), &ops_definitions()).await {
            Ok(ops) => tracing::info!(
                changed = ops.changed,
                "/ops is registered in the ops server"
            ),
            Err(error) => tracing::warn!(%error, "couldn't register /ops in the ops server"),
        }
    }
    Ok(report.ids)
}

/// The in-process pieces built from the client: caches, and the composed
/// application (engine over the `DiscordPort`, modules, bot, API).
struct Parts {
    app: App,
    mentions: CommandMentions,
    guilds: Arc<GuildCache>,
    members: Arc<MemberCache>,
}

impl Parts {
    fn new(
        config: &Config,
        options: &Options,
        db: &Db,
        client: &DiscordClient,
        ready: &Arc<Readiness>,
    ) -> Result<Self, ServeError> {
        let mentions = CommandMentions::default();
        let guilds = Arc::new(GuildCache::new());
        let members = Arc::new(MemberCache::new(
            MemberCache::CAPACITY,
            MemberCache::REST_TTL,
        ));
        let facts = Facts::new(client.clone(), Arc::clone(&guilds), Arc::clone(&members));
        let discord_base = match &options.discord {
            DiscordMode::Off { api_base } => Some(api_base.as_str()),
            DiscordMode::Connect => None,
        };
        let app = App::compose(
            config,
            db.clone(),
            Arc::new(DiscordPort::new(facts, mentions.clone())),
            Arc::new(DiscordResponder::new(client.clone(), mentions.clone())),
            Arc::clone(&guilds),
            ready,
            discord_base,
        )
        .map_err(|e| ServeError::Startup(format!("couldn't start the API: {e}")))?;
        Ok(Self {
            app,
            mentions,
            guilds,
            members,
        })
    }
}

/// Step 5: bind and serve HTTP (the API, `/livez` at once, `/readyz`
/// false until ready) until `stop`.
async fn http(
    config: &Config,
    app: axum::Router,
    stop: &CancellationToken,
) -> Result<JoinHandle<()>, ServeError> {
    let listener = tokio::net::TcpListener::bind(config.listen_addr)
        .await
        .map_err(|e| {
            ServeError::Startup(format!("couldn't listen on {}: {e}", config.listen_addr))
        })?;
    let stop = stop.clone();
    Ok(tokio::spawn(async move {
        let shutdown = async move { stop.cancelled().await };
        if let Err(error) = quack_api::serve(listener, app, shutdown).await {
            tracing::error!(%error, "the HTTP server stopped");
        }
    }))
}

/// Step 8: the listener, the caches, and the routing loop.
async fn notifications(
    engine: &Engine,
    runner: &Arc<OnceLock<Runner>>,
    stop: &CancellationToken,
) -> Result<JoinHandle<()>, ServeError> {
    let db = engine.db();
    let listener = Listener::connect(db.connect_options())
        .await
        .map_err(failed("couldn't listen for notifications"))?;
    engine
        .rules_cache()
        .load_all(db)
        .await
        .map_err(failed("couldn't load the rules"))?;
    engine
        .config_cache()
        .load_all(db)
        .await
        .map_err(failed("couldn't load the settings"))?;
    Ok(tokio::spawn(listen::route(
        listener,
        engine.clone(),
        Arc::clone(runner),
        stop.clone(),
    )))
}

/// Step 9: the gateway shard feeding the bot; waits for the servers to
/// load. Off (the test seam), the gateway counts as connected.
async fn gateway(
    config: &Config,
    options: &Options,
    parts: &Parts,
    client: &DiscordClient,
    stop: &CancellationToken,
    gateway_lost: &CancellationToken,
    tasks: &mut Vec<JoinHandle<()>>,
) -> GatewaySource {
    let (DiscordMode::Connect, Some(discord)) = (&options.discord, &config.discord) else {
        return GatewaySource::Off;
    };
    let gateway = Gateway::new(
        discord.token.expose().to_owned(),
        client,
        Arc::clone(&parts.guilds),
        Arc::clone(&parts.members),
    )
    .await;
    let bot = parts.app.bot.clone();
    let status = gateway.status();
    let gateway_stop = stop.clone();
    let on_dropped = parts.app.modules.on_dropped();
    let ended = gateway_lost.clone();
    tasks.push(tokio::spawn(async move {
        let handler = move |event| {
            let bot = bot.clone();
            async move { bot.on_event(event).await }
        };
        let result = gateway.run(handler, on_dropped, gateway_stop.clone()).await;
        if let Err(error) = &result {
            tracing::error!(%error, "the gateway stopped");
        }
        // A gateway that ends on its own (a terminal close such as 4014)
        // stops the process, so its supervisor can start a working one.
        if !gateway_stop.is_cancelled() {
            ended.cancel();
            gateway_stop.cancel();
        }
    }));
    wait_for_servers(parts.app.engine.db(), &parts.guilds, &status, stop).await;
    GatewaySource::Shard(status)
}

/// Runs the whole startup sequence; `began` is when the process started.
pub(super) async fn start(
    config: &Config,
    options: &Options,
    ready: Arc<Readiness>,
    stop: CancellationToken,
    began: Instant,
) -> Result<Started, ServeError> {
    let (db, migrations) = database(config, options, &ready).await?;
    let client = client(config, options)?;
    let (fence, fence_lost, fence_watch) = fence(&db, &ready, &client, &stop).await?;
    let mut tasks = vec![fence_watch];
    rest(&client, options).await?;
    let parts = Parts::new(config, options, &db, &client, &ready)?;
    tasks.push(http(config, parts.app.router.clone(), &stop).await?);
    if options.discord == DiscordMode::Connect {
        parts.mentions.set(sync_commands(config, &client).await?);
    }
    let runner_cell = Arc::new(OnceLock::new());
    let engine = parts.app.engine.clone();
    tasks.push(notifications(&engine, &runner_cell, &stop).await?);
    let gateway_lost = CancellationToken::new();
    let gateway = gateway(
        config,
        options,
        &parts,
        &client,
        &stop,
        &gateway_lost,
        &mut tasks,
    )
    .await;
    tasks.extend(
        parts
            .app
            .modules
            .start(&engine, &stop)
            .await
            .map_err(failed("couldn't start the modules"))?,
    );
    let runner = start_runner(config, &parts.app, &db).await?;
    let _ = runner_cell.set(runner.clone());
    quack_telemetry::metrics()
        .runtime
        .observe_tokio(tokio::runtime::Handle::current());
    let gauges = Gauges::install();
    let (gauge_stop, gauge_db) = (stop.clone(), db.clone());
    tasks.push(tokio::spawn(async move {
        tokio::select! {
            () = gauge_stop.cancelled() => {}
            () = gauges.run(gauge_db) => {}
        }
    }));
    let ops = parts.app.ops.clone();
    if let Some(ops) = &ops {
        start_ops(ops, &gateway, migrations, began, &stop, &mut tasks).await;
    }
    tasks.push(tokio::spawn(ready::refresh(
        Arc::clone(&ready),
        gateway,
        runner.clone(),
        stop.clone(),
    )));
    Ok(Started {
        db,
        client,
        runner: Some(runner),
        tasks,
        fence,
        fence_lost,
        gateway_lost,
        modules: Arc::clone(&parts.app.modules),
        ops,
    })
}

/// Ops (§21): reads the gateway, records the run, posts `ops.started`,
/// and starts its periodic work.
async fn start_ops(
    ops: &quack_ops::Ops,
    gateway: &GatewaySource,
    migrations: usize,
    began: Instant,
    stop: &CancellationToken,
    tasks: &mut Vec<JoinHandle<()>>,
) {
    if let GatewaySource::Shard(status) = gateway {
        let status = Arc::clone(status);
        ops.set_gateway(Arc::new(move || {
            let counts = status.counts();
            quack_ops::GatewaySnapshot {
                connected: status.is_connected(),
                latency: status.heartbeat_latency(),
                identifies: counts.identifies,
                resumes: counts.resumes,
                drops: counts.drops,
                connect_failures: counts.connect_failures,
                invalid_sessions: counts.invalid_sessions,
            }
        }));
    }
    if let Err(error) = ops.record_start(migrations, began.elapsed()).await {
        tracing::warn!(%error, "couldn't record this run for ops");
    }
    tasks.extend(ops.start(stop));
}

/// Waits until the session is connected and every installed server has
/// loaded, or 30 seconds (§17.5 step 9).
async fn wait_for_servers(
    db: &Db,
    guilds: &GuildCache,
    status: &quack_discord::gateway::GatewayStatus,
    stop: &CancellationToken,
) {
    let until = Instant::now() + LOAD_WAIT;
    let installed = match db.conn().await {
        Ok(mut conn) => quack_db::guilds::installed(&mut conn)
            .await
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    while Instant::now() < until && !stop.is_cancelled() {
        if status.is_connected() && installed.iter().all(|g| guilds.is_trusted(*g)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The job runner with the engine's handlers and the modules' (§16.4).
async fn start_runner(config: &Config, app: &App, db: &Db) -> Result<Runner, ServeError> {
    {
        let mut conn = db
            .conn()
            .await
            .map_err(failed("couldn't reach the database"))?;
        ensure_housekeeping(&mut conn)
            .await
            .map_err(failed("couldn't schedule housekeeping"))?;
    }
    let runner = quack_engine::jobs::runner(
        app.engine.clone(),
        RunnerConfig::new(config.worker_concurrency),
        app.module_jobs(),
    );
    runner.start();
    Ok(runner)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use std::sync::Arc;
    use std::time::Duration;

    use quack_db::Fence;
    use quack_discord::{ClientConfig, DiscordClient, NotSentCause, Outcome};
    use quack_testkit::db::TestDb;
    use tokio::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn losing_the_fence_closes_discord_to_new_calls_at_once() {
        let test = TestDb::new().await.unwrap();
        let fence = Fence::try_acquire(test.db.connect_options())
            .await
            .unwrap()
            .unwrap();
        let mut config = ClientConfig::new("token", 42);
        "http://127.0.0.1:9".clone_into(&mut config.api_base);
        let client = DiscordClient::new(&config).unwrap();
        let (stop, lost) = (CancellationToken::new(), CancellationToken::new());
        let watch = super::watch_fence(
            Arc::new(Mutex::new(Some(fence))),
            client.clone(),
            stop.clone(),
            lost.clone(),
        );
        // Another session ends the fence's connection.
        test.execute(
            "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(15), lost.cancelled())
            .await
            .unwrap();
        assert!(stop.is_cancelled(), "the process stops");
        assert!(
            matches!(
                client.current_user().await,
                Outcome::NotSent(NotSentCause::ShuttingDown)
            ),
            "no Discord call starts after the fence is lost"
        );
        watch.await.unwrap();
    }
}
