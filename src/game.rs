use crate::api::{spawn_ndjson_reader, ApiError, LichessClient};
use crate::chat::{handle_chat_line, ChatContext};
use crate::config::SharedConfig;
use crate::models::{GameEvent, GameFull, GameState};
use crate::uci::{SearchParams, SearchResult, UciEngine};
use anyhow::Result;
use std::time::Duration;
use tracing::{error, info, warn};

/// Plays a single Lichess game from start to finish using a dedicated UCI engine instance.
pub async fn play_game(
    game_id: String,
    api: LichessClient,
    shared_cfg: SharedConfig,
    my_id: String,
    my_username: String,
) {
    let game_url = format!("{}{game_id}", shared_cfg.get().url);
    if let Err(e) = play_game_inner(&game_id, &game_url, &api, &shared_cfg, &my_id, &my_username).await {
        error!("[{game_id}] Game {game_url} aborted with error: {e:#}");
    }
}

async fn play_game_inner(
    game_id: &str,
    game_url: &str,
    api: &LichessClient,
    shared_cfg: &SharedConfig,
    my_id: &str,
    my_username: &str,
) -> Result<()> {
    let mut engine: Option<UciEngine> = None;
    let mut is_white = true;
    let mut initial_fen = "startpos".to_string();
    let mut opponent_name = String::new();
    let mut sent_hello = false;
    let mut last_ply_played: Option<usize> = None;
    let mut last_search: Option<SearchResult> = None;

    for reconnect_attempt in 0..10 {
        let resp = match api.open_game_stream(game_id).await {
            Ok(r) => r,
            Err(ApiError::RateLimited { retry_after }) => {
                warn!("[{game_id}] Stream rate-limited, waiting {}s", retry_after.as_secs());
                tokio::time::sleep(retry_after).await;
                continue;
            }
            Err(ApiError::Other(e)) => {
                warn!("[{game_id}] Stream connect failed (attempt {}): {e:#}", reconnect_attempt + 1);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        let mut rx = spawn_ndjson_reader(resp);
        let mut game_over = false;

        while let Some(line_res) = rx.recv().await {
            let line = match line_res {
                Ok(l) => l,
                Err(e) => {
                    warn!("[{game_id}] Stream interrupted: {e:#}");
                    break;
                }
            };
            if line.is_empty() {
                continue;
            }

            let event: GameEvent = match serde_json::from_str(&line) {
                Ok(ev) => ev,
                Err(e) => {
                    warn!("[{game_id}] Failed to parse event: {e} | raw: {line}");
                    continue;
                }
            };

            let state: GameState = match event {
                GameEvent::GameFull(full) => {
                    let GameFull {
                        speed,
                        initial_fen: fen,
                        white,
                        black,
                        state,
                    } = *full;

                    is_white = white.id.eq_ignore_ascii_case(my_id);
                    let white_name = if white.name.is_empty() { "Anonymous" } else { &white.name };
                    let black_name = if black.name.is_empty() { "Anonymous" } else { &black.name };
                    opponent_name = if is_white { black_name.to_string() } else { white_name.to_string() };
                    initial_fen = fen;

                    if engine.is_none() {
                        info!(
                            "+++ {game_url} | {} ({}) vs {} ({}) | {speed}",
                            white_name,
                            white.rating.map(|r| r.to_string()).unwrap_or_else(|| "?".into()),
                            black_name,
                            black.rating.map(|r| r.to_string()).unwrap_or_else(|| "?".into()),
                        );
                        let cfg = shared_cfg.get();
                        let uci = UciEngine::spawn(&cfg.engine, Some(&speed), game_id).await?;
                        engine = Some(uci);
                    }

                    if !sent_hello && state.move_list().len() <= 1 {
                        sent_hello = true;
                        let cfg = shared_cfg.get();
                        spawn_greetings(
                            api,
                            game_id,
                            &cfg.greeting.hello,
                            &cfg.greeting.hello_spectators,
                            &opponent_name,
                            my_username,
                        );
                    }
                    state
                }
                GameEvent::GameState(st) => st,
                GameEvent::ChatLine { username, text, room } => {
                    let eng_name = engine
                        .as_ref()
                        .map(|e| e.engine_name())
                        .unwrap_or("UCI Engine");
                    let cfg = shared_cfg.get();
                    let ctx = ChatContext {
                        game_id,
                        game_url,
                        my_username,
                        engine_name: eng_name,
                        bot_is_white: is_white,
                        expose_eval_to_opponent: cfg.chat.expose_eval_to_opponent,
                        last_search: last_search.as_ref(),
                    };
                    handle_chat_line(api, &ctx, &room, &username, &text);
                    continue;
                }
                GameEvent::Unknown => {
                    continue;
                }
            };

            if !state.is_active() {
                let ply = state.move_list().len();
                info!(
                    "--- {game_url} | Game over after {ply} plies: status={} winner={}",
                    state.status,
                    state.winner.as_deref().unwrap_or("draw/none")
                );
                let cfg = shared_cfg.get();
                spawn_greetings(
                    api,
                    game_id,
                    &cfg.greeting.goodbye,
                    &cfg.greeting.goodbye_spectators,
                    &opponent_name,
                    my_username,
                );
                game_over = true;
                break;
            }

            let ply = state.move_list().len();
            if !is_our_turn(&initial_fen, ply, is_white) || last_ply_played == Some(ply) {
                continue;
            }

            let Some(uci) = engine.as_mut() else {
                continue;
            };

            let cfg = shared_cfg.get();
            let overhead = cfg.move_overhead;
            let wtime = if is_white {
                state.wtime.saturating_sub(overhead).max(50)
            } else {
                state.wtime.max(50)
            };
            let btime = if !is_white {
                state.btime.saturating_sub(overhead).max(50)
            } else {
                state.btime.max(50)
            };

            let params = SearchParams {
                initial_fen: initial_fen.clone(),
                moves: state.moves.clone(),
                wtime_ms: wtime,
                btime_ms: btime,
                winc_ms: state.winc,
                binc_ms: state.binc,
            };

            let search = uci.best_move(&params).await?;
            if let Some(ref raw_info) = search.raw_info {
                info!("[{game_id}] {raw_info}");
            }
            info!(
                "[{game_id}] ply {ply} -> bestmove {} (w={}ms b={}ms)",
                search.best_move, state.wtime, state.btime
            );
            api.make_move(game_id, &search.best_move).await?;
            last_search = Some(search);
            last_ply_played = Some(ply);
        }

        if game_over {
            break;
        }
        warn!("[{game_id}] Stream closed while active; reconnecting...");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    if let Some(uci) = engine {
        uci.quit().await;
    }
    Ok(())
}

fn is_our_turn(initial_fen: &str, ply: usize, is_white: bool) -> bool {
    let white_starts = if initial_fen == "startpos" {
        true
    } else {
        initial_fen.split_whitespace().nth(1).unwrap_or("w") == "w"
    };
    let white_to_move = if ply % 2 == 0 {
        white_starts
    } else {
        !white_starts
    };
    white_to_move == is_white
}

fn spawn_greetings(
    api: &LichessClient,
    game_id: &str,
    player_msg: &str,
    spectator_msg: &str,
    opponent: &str,
    me: &str,
) {
    let fmt = |tpl: &str| tpl.replace("{opponent}", opponent).replace("{me}", me);
    let p_msg = if player_msg.is_empty() { None } else { Some(fmt(player_msg)) };
    let s_msg = if spectator_msg.is_empty() { None } else { Some(fmt(spectator_msg)) };
    if p_msg.is_none() && s_msg.is_none() {
        return;
    }
    let api_clone = api.clone();
    let gid = game_id.to_string();
    tokio::spawn(async move {
        if let Some(m) = p_msg {
            api_clone.send_chat(&gid, "player", &m).await;
        }
        if let Some(m) = s_msg {
            api_clone.send_chat(&gid, "spectator", &m).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_calculation_startpos_and_fen() {
        assert!(is_our_turn("startpos", 0, true));
        assert!(!is_our_turn("startpos", 0, false));
        assert!(!is_our_turn("startpos", 1, true));
        assert!(is_our_turn("startpos", 1, false));

        // Black to move FEN
        let black_fen = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 1";
        assert!(!is_our_turn(black_fen, 0, true));
        assert!(is_our_turn(black_fen, 0, false));
        assert!(is_our_turn(black_fen, 1, true));
    }

    #[test]
    fn parses_anonymous_game_full_with_null_fields() {
        let raw = r#"{
            "type": "gameFull",
            "id": "4Lpc5OVi",
            "rated": false,
            "speed": "bullet",
            "initialFen": null,
            "white": {"id": null, "name": null, "rating": null},
            "black": {"id": "kittyenginev5", "name": "KittyEngineV5", "title": "BOT", "rating": 2718},
            "state": {
                "type": "gameState",
                "moves": "",
                "wtime": 60000,
                "btime": 60000,
                "winc": 1000,
                "binc": 1000,
                "status": "started",
                "winner": null
            }
        }"#;
        let ev: GameEvent = serde_json::from_str(raw).expect("anonymous gameFull must parse");
        let GameEvent::GameFull(full) = ev else {
            panic!("expected GameFull");
        };
        assert_eq!(full.initial_fen, "startpos");
        assert_eq!(full.white.id, "");
        assert_eq!(full.white.name, "");
        assert_eq!(full.black.id, "kittyenginev5");
        assert!(full.state.is_active());
    }
}
