mod api;
mod challenge;
mod chat;
mod config;
mod game;
mod logging;
mod matchmaking;
mod models;
mod puzzle;
mod uci;

use crate::api::{spawn_ndjson_reader, ApiError, LichessClient};
use crate::challenge::evaluate_challenge;
use crate::config::{CliOverrides, SharedConfig};
use crate::logging::{DailyBufferedWriter, AUTO_LOG_DIR};
use crate::matchmaking::Matchmaker;
use crate::models::{Challenge, StreamEvent};
use crate::uci::UciEngine;
use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter, Layer};

const EVENT_STREAM_SILENCE_SECS: u64 = 90;
const RESTART_DELAY_SECS: u64 = 600; // 10 minutes on fatal disconnect

#[derive(Debug, Clone, Copy, ValueEnum)]
enum MatchmakingArg {
    On,
    Off,
}

#[derive(Debug, Parser)]
#[command(name = "lichess-bot-rust", version, about = "Fast UCI-only Lichess Bot in Rust")]
struct Cli {
    /// Path to YAML configuration file
    #[arg(long, default_value = "./config.yml")]
    config: PathBuf,

    /// Override matchmaking for this run without editing config.yml
    #[arg(long, value_enum)]
    matchmaking_mode: Option<MatchmakingArg>,

    /// Only wait for and accept human challenges (regardless of ELO), disabling bot matchmaking and bot challenges
    #[arg(long)]
    human_only: bool,

    /// Puzzle-only mode: fetch and solve Lichess puzzles with the configured movetime_ms
    #[arg(long)]
    puzzle_only: bool,

    /// Enable verbose debug logging
    #[arg(short, long)]
    verbose: bool,

    /// Optional explicit log file path (overrides default daily logs/logs_YYYY_MM_DD.txt)
    #[arg(short = 'l', long)]
    logfile: Option<PathBuf>,

    /// Disable automatic file logging to logs/
    #[arg(long)]
    disable_auto_logging: bool,
}

struct ActiveGame {
    opponent: String,
    is_bot: bool,
}

fn init_logging(cli: &Cli) -> Vec<WorkerGuard> {
    let (console_filter_str, file_filter_str) = if cli.verbose {
        (
            "lichess_bot_rust=debug,game_move=info,info",
            "lichess_bot_rust=debug,game_move=off,info",
        )
    } else {
        (
            "lichess_bot_rust=info,game_move=info,warn",
            "lichess_bot_rust=info,game_move=off,warn",
        )
    };
    let (nb_stdout, stdout_guard) = tracing_appender::non_blocking(std::io::stdout());
    let console_layer = fmt::layer()
        .with_writer(nb_stdout)
        .with_target(false)
        .with_filter(EnvFilter::new(console_filter_str));

    if cli.disable_auto_logging && cli.logfile.is_none() {
        tracing_subscriber::registry().with(console_layer).init();
        return vec![stdout_guard];
    }

    let writer = match cli.logfile {
        Some(ref path) => DailyBufferedWriter::fixed(path),
        None => DailyBufferedWriter::daily(AUTO_LOG_DIR, "logs"),
    };
    let (nb_file, file_guard) = tracing_appender::non_blocking(writer);

    let file_layer = fmt::layer()
        .with_writer(nb_file)
        .with_ansi(false)
        .with_target(false)
        .with_filter(EnvFilter::new(file_filter_str));

    tracing_subscriber::registry()
        .with(console_layer)
        .with(file_layer)
        .init();

    vec![stdout_guard, file_guard]
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let _log_guard = init_logging(&cli);

    let overrides = CliOverrides {
        matchmaking_mode: cli.matchmaking_mode.map(|m| matches!(m, MatchmakingArg::On)),
        human_only: cli.human_only,
    };

    loop {
        match run_bot(&cli.config, overrides.clone(), cli.puzzle_only).await {
            Ok(()) => {
                info!("Bot stopped cleanly.");
                break;
            }
            Err(e) => {
                error!("Bot encountered a fatal error / disconnection: {e:#}");
                warn!("Waiting 10 minutes ({RESTART_DELAY_SECS}s) before restarting...");
                for remaining in (1..=RESTART_DELAY_SECS).rev() {
                    if remaining % 60 == 0 {
                        info!("Restarting in {} minute(s)...", remaining / 60);
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        _ = tokio::signal::ctrl_c() => {
                            info!("Ctrl-C received during wait. Exiting.");
                            return;
                        }
                    }
                }
                info!("Restarting bot now...");
            }
        }
    }
}

async fn run_bot(config_path: &PathBuf, overrides: CliOverrides, puzzle_only: bool) -> Result<()> {
    let shared_cfg = SharedConfig::load(config_path, overrides)?;
    let cfg = shared_cfg.get();

    info!("=== LichessBotClient v{} ===", env!("CARGO_PKG_VERSION"));
    if puzzle_only {
        let api = LichessClient::new(&cfg.token, &cfg.url)?;
        let profile = api.get_profile().await?;
        info!("Welcome {}! Connected to {}", profile.username, cfg.url);
        return puzzle::run_puzzle_mode(api, shared_cfg).await;
    }

    if shared_cfg.is_human_only() {
        info!("Mode: HUMAN-ONLY (waiting for human challenges only, no ELO limit)");
    } else if cfg.games.auto_matchmaking {
        let bot_elo = cfg
            .games
            .bot_elo_range
            .map(|r| format!("+-{r}"))
            .unwrap_or_else(|| "any".into());
        let human_elo = cfg
            .games
            .human_elo_range
            .map(|r| format!("+-{r}"))
            .unwrap_or_else(|| "any".into());
        let bot_rated = if cfg.games.bot_must_be_rated { "rated" } else { "any" };
        info!(
            "Mode: MATCHMAKING + INCOMING (bots: {bot_rated}, ELO {bot_elo}; humans: ELO {human_elo})"
        );
    } else {
        info!("Mode: WAIT-ONLY (no outgoing matchmaking)");
    }

    // Verify engine startup
    info!("Checking UCI engine configuration...");
    let test_engine = UciEngine::spawn(&cfg.engine, None, "startup-check").await?;
    let engine_name = test_engine.engine_name().to_string();
    test_engine.quit().await;
    info!("UCI engine OK ({engine_name})");

    // Verify Lichess API token & profile
    let api = LichessClient::new(&cfg.token, &cfg.url)?;
    api.verify_token().await?;
    let mut profile = api.get_profile().await?;
    if !profile.is_bot() {
        bail!("Account '{}' is not a BOT account!", profile.username);
    }
    info!("Welcome {}! Connected to {}", profile.username, cfg.url);

    let mut active_games: HashMap<String, ActiveGame> = HashMap::new();
    let mut known_challenge_opponents: HashMap<String, (String, bool)> = HashMap::new();
    let mut started_game_ids: HashSet<String> = HashSet::new();
    let mut matchmaker = Matchmaker::new();
    let (game_done_tx, mut game_done_rx) = mpsc::channel::<String>(32);
    let (opp_info_tx, mut opp_info_rx) = mpsc::channel::<(String, String, bool)>(32);

    let mut mm_interval = tokio::time::interval(Duration::from_secs(2));
    mm_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Event stream reconnect loop with exponential backoff on rapid disconnects
    let mut reconnect_backoff_secs: u64 = 2;
    loop {
        let resp = match api.open_event_stream().await {
            Ok(r) => r,
            Err(ApiError::RateLimited { retry_after }) => {
                warn!("Event stream rate-limited (429). Sleeping {}s before reconnecting...", retry_after.as_secs());
                tokio::select! {
                    _ = tokio::time::sleep(retry_after) => continue,
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                }
            }
            Err(ApiError::Other(e)) => return Err(e),
        };

        let connected_at = std::time::Instant::now();
        matchmaker.defer_after_reconnect();

        // Sync any already-active games from Lichess before matchmaking or accepting new challenges
        if let Ok(playing) = api.get_playing_games().await {
            if !playing.is_empty() {
                info!("Found {} ongoing game(s) on Lichess after connect/reconnect.", playing.len());
                for g in playing {
                    if let Some(gid) = g.resolved_id().map(str::to_string) {
                        let opp_name = g
                            .opponent
                            .as_ref()
                            .and_then(|o| o.username.clone())
                            .unwrap_or_default();
                        let opp_is_bot = match g.opponent.as_ref().and_then(|o| o.title.as_deref()) {
                            Some("BOT") => true,
                            Some(_) => false,
                            // Conservative default until GameFull confirms whether the resumed opponent is BOT or human
                            None => true,
                        };
                        active_games.entry(gid).or_insert(ActiveGame {
                            opponent: opp_name,
                            is_bot: opp_is_bot,
                        });
                    }
                }
            }
        }

        info!("Listening to Lichess event stream...");
        let mut event_rx = spawn_ndjson_reader(resp);

        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("Ctrl-C received. Shutting down...");
                    return Ok(());
                }

                Some(done_id) = game_done_rx.recv() => {
                    let finished = active_games.remove(&done_id);
                    started_game_ids.remove(&done_id);
                    matchmaker.on_game_finished(finished.as_ref().map(|g| g.opponent.as_str()));
                    if let Ok(fresh) = api.get_profile().await {
                        profile = fresh;
                    }
                }

                Some((gid, opp_name, opp_is_bot)) = opp_info_rx.recv() => {
                    if let Some(entry) = active_games.get_mut(&gid) {
                        if !opp_name.is_empty() {
                            entry.opponent = opp_name;
                        }
                        entry.is_bot = opp_is_bot;
                    }
                }

                _ = mm_interval.tick() => {
                    let current_cfg = shared_cfg.get();
                    let pending_in_total = known_challenge_opponents.len();
                    let pending_in_bots = known_challenge_opponents.values().filter(|(_, b)| *b).count();
                    let active_total = active_games.len() + pending_in_total;
                    let active_bots = active_games.values().filter(|g| g.is_bot).count() + pending_in_bots;
                    matchmaker.tick(&api, &current_cfg.games, &profile, active_total, active_bots).await;
                }

                maybe_line = tokio::time::timeout(Duration::from_secs(EVENT_STREAM_SILENCE_SECS), event_rx.recv()) => {
                    let line_res = match maybe_line {
                        Ok(Some(res)) => res,
                        Ok(None) => {
                            warn!("Event stream closed by remote host. Reconnecting...");
                            break;
                        }
                        Err(_) => {
                            warn!("No events or pings on event stream for {EVENT_STREAM_SILENCE_SECS}s. Reconnecting...");
                            break;
                        }
                    };

                    let line = match line_res {
                        Ok(l) => l,
                        Err(e) => {
                            warn!("Event stream read error: {e:#}. Reconnecting...");
                            break;
                        }
                    };

                    if line.is_empty() {
                        continue; // Keepalive ping
                    }

                    let event: StreamEvent = match serde_json::from_str(&line) {
                        Ok(ev) => ev,
                        Err(e) => {
                            warn!("Failed to parse stream event: {e} | raw: {line}");
                            continue;
                        }
                    };

                    match event {
                        StreamEvent::Challenge { challenge } => {
                            handle_incoming_challenge(
                                &api,
                                &shared_cfg,
                                &profile.username,
                                &active_games,
                                &mut known_challenge_opponents,
                                matchmaker.has_pending(),
                                &challenge,
                            )
                            .await;
                        }
                        StreamEvent::ChallengeCanceled { challenge } => {
                            info!("Challenge {} canceled.", challenge.id);
                            known_challenge_opponents.remove(&challenge.id);
                        }
                        StreamEvent::ChallengeDeclined { challenge } => {
                            let dest = challenge.dest_user_name();
                            info!(
                                "Challenge {} declined by {} ({})",
                                challenge.id,
                                dest,
                                challenge.decline_reason.as_deref().unwrap_or("unknown")
                            );
                            // Only put the opponent on cooldown if WE sent this challenge
                            if challenge.challenger_name().eq_ignore_ascii_case(&profile.username) {
                                let tc_key = challenge.time_control_key();
                                matchmaker.on_challenge_declined(
                                    &challenge.id,
                                    dest,
                                    tc_key.as_deref(),
                                    challenge.decline_reason_key.as_deref(),
                                );
                            }
                        }
                        StreamEvent::GameStart { game } => {
                            let Some(gid) = game.resolved_id().map(str::to_string) else {
                                warn!("Received gameStart without id/gameId");
                                continue;
                            };
                            if started_game_ids.contains(&gid) {
                                continue;
                            }
                            started_game_ids.insert(gid.clone());
                            let outgoing_opp = matchmaker.on_challenge_accepted(&gid);
                            let was_outgoing_bot = outgoing_opp.is_some();

                            let (opp_name, opp_is_bot) = known_challenge_opponents
                                .remove(&gid)
                                .unwrap_or_else(|| {
                                    let name = game
                                        .opponent
                                        .as_ref()
                                        .and_then(|o| o.username.clone())
                                        .filter(|s| !s.is_empty())
                                        .or(outgoing_opp)
                                        .unwrap_or_default();
                                    let is_bot_title = game
                                        .opponent
                                        .as_ref()
                                        .and_then(|o| o.title.as_deref())
                                        == Some("BOT");
                                    let already_marked_bot =
                                        active_games.get(&gid).is_some_and(|g| g.is_bot);
                                    (name, was_outgoing_bot || is_bot_title || already_marked_bot)
                                });

                            active_games.insert(
                                gid.clone(),
                                ActiveGame {
                                    opponent: opp_name,
                                    is_bot: opp_is_bot,
                                },
                            );

                            let api_clone = api.clone();
                            let cfg_clone = shared_cfg.clone();
                            let my_id = profile.id.clone();
                            let my_name = profile.username.clone();
                            let done_tx = game_done_tx.clone();
                            let info_tx = opp_info_tx.clone();

                            tokio::spawn(async move {
                                game::play_game(gid.clone(), api_clone, cfg_clone, my_id, my_name, info_tx).await;
                                let _ = done_tx.send(gid).await;
                            });
                        }
                        StreamEvent::GameFinish { game } => {
                            info!("Event: gameFinish {}", game.resolved_id().unwrap_or("unknown"));
                        }
                        StreamEvent::Unknown => {}
                    }
                }
            }
        }

        if connected_at.elapsed() >= Duration::from_secs(10) {
            reconnect_backoff_secs = 2;
        } else {
            warn!("Event stream dropped quickly; waiting {reconnect_backoff_secs}s before reconnecting...");
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(reconnect_backoff_secs)) => {}
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
        if connected_at.elapsed() < Duration::from_secs(10) {
            reconnect_backoff_secs = (reconnect_backoff_secs * 2).min(30);
        }
    }
}

async fn handle_incoming_challenge(
    api: &LichessClient,
    shared_cfg: &SharedConfig,
    my_username: &str,
    active_games: &HashMap<String, ActiveGame>,
    known_opponents: &mut HashMap<String, (String, bool)>,
    has_pending_outgoing_bot: bool,
    challenge: &Challenge,
) {
    let challenger_name = challenge.challenger_name();
    if challenger_name.eq_ignore_ascii_case(my_username) {
        return; // Outgoing challenge we sent ourselves
    }

    let cfg = shared_cfg.get();
    let gcfg = &cfg.games;
    let is_bot = challenge.challenger_is_bot();
    let outgoing_bot_slot = usize::from(has_pending_outgoing_bot);
    let pending_total = known_opponents.len() + outgoing_bot_slot;
    let pending_bots = known_opponents.values().filter(|(_, b)| *b).count() + outgoing_bot_slot;
    let active_total = active_games.len() + pending_total;
    let active_bots = active_games.values().filter(|g| g.is_bot).count() + pending_bots;
    let max_bot_games = gcfg.concurrency.saturating_sub(gcfg.reserved_for_humans);

    // Check concurrency slots (including in-flight accepted and outgoing matchmaking challenges)
    if active_total >= gcfg.concurrency || (is_bot && active_bots >= max_bot_games) {
        info!(
            "Declining challenge {} from {} (later: total {}/{}, bots {}/{})",
            challenge.id, challenger_name, active_total, gcfg.concurrency, active_bots, max_bot_games
        );
        let _ = api.decline_challenge(&challenge.id, "later").await;
        return;
    }

    let games_with_user = active_games
        .values()
        .filter(|g| g.opponent.eq_ignore_ascii_case(challenger_name))
        .count();

    match evaluate_challenge(
        challenge,
        gcfg,
        my_username,
        shared_cfg.is_human_only(),
        games_with_user,
    ) {
        Ok(()) => {
            info!(
                "Accepting {} {} challenge {} from {} ({})",
                if challenge.rated { "rated" } else { "casual" },
                challenge.speed,
                challenge.id,
                challenger_name,
                if is_bot { "BOT" } else { "HUMAN" }
            );
            known_opponents.insert(
                challenge.id.clone(),
                (challenger_name.to_string(), is_bot),
            );
            if let Err(e) = api.accept_challenge(&challenge.id).await {
                warn!("Failed to accept challenge {}: {e:#}", challenge.id);
                known_opponents.remove(&challenge.id);
            }
        }
        Err(reason) => {
            info!(
                "Declining challenge {} from {} ({}) — reason: {reason}",
                challenge.id,
                challenger_name,
                if is_bot { "BOT" } else { "HUMAN" }
            );
            let _ = api.decline_challenge(&challenge.id, reason).await;
        }
    }
}
