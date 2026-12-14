use crate::api::{spawn_ndjson_reader, ApiError, LichessClient};
use crate::chat::{handle_chat_line, ChatContext};
use crate::config::SharedConfig;
use crate::logging::{
    write_game_record, GameRecord, MoveRecord, MoveUciInfo, PlayerRecord,
};
use crate::models::{GameEvent, GameFull, GameState};
use crate::uci::{SearchParams, SearchResult, UciEngine};
use anyhow::Result;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

/// Lichess auto-aborts if ply 0 or ply 1 takes >30s; send UCI `stop` at 20s to guarantee a move in time.
const FIRST_MOVE_STOP_SECS: u64 = 20;

struct GameRecorder {
    game_id: String,
    tc: String,
    white_starts: bool,
    bot_is_white: bool,
    white: PlayerRecord,
    black: PlayerRecord,
    moves: Vec<MoveRecord>,
    pending_search: Option<(usize, SearchResult)>,
}

impl GameRecorder {
    fn new(
        game_id: &str,
        tc: String,
        initial_fen: &str,
        bot_is_white: bool,
        white: PlayerRecord,
        black: PlayerRecord,
    ) -> Self {
        Self {
            game_id: game_id.to_string(),
            tc,
            white_starts: fen_white_starts(initial_fen),
            bot_is_white,
            white,
            black,
            moves: Vec::with_capacity(256),
            pending_search: None,
        }
    }

    fn set_pending_search(&mut self, ply_1based: usize, search: SearchResult) {
        self.pending_search = Some((ply_1based, search));
    }

    fn sync_moves(&mut self, state: &GameState) {
        let total = state.ply();
        let already = self.moves.len();
        if total <= already {
            return;
        }
        for (idx, mv) in state.moves.split_whitespace().enumerate().skip(already) {
            let ply_num = idx + 1;
            let is_white_move = if idx % 2 == 0 {
                self.white_starts
            } else {
                !self.white_starts
            };
            let time_remain_ms = if idx + 1 == total {
                Some(if is_white_move { state.wtime } else { state.btime })
            } else {
                None
            };
            let uci_info = match self.pending_search.as_ref() {
                Some((p, _)) if *p == ply_num => self
                    .pending_search
                    .take()
                    .map(|(_, s)| MoveUciInfo::from(&s)),
                _ => None,
            };
            self.moves.push(MoveRecord {
                ply: ply_num,
                uci_move: mv.to_string(),
                time_remain_ms,
                uci_info,
            });
        }
    }

    fn finish_and_flush(mut self, status: &str, winner_raw: Option<&str>) {
        // Preserve the last engine move if the game ended/errored before Lichess echoed it
        if let Some((ply_num, search)) = self.pending_search.take() {
            if ply_num == self.moves.len() + 1 {
                self.moves.push(MoveRecord {
                    ply: ply_num,
                    uci_move: search.best_move.clone(),
                    time_remain_ms: None,
                    uci_info: Some(MoveUciInfo::from(&search)),
                });
            }
        }

        let bot_color = if self.bot_is_white { "w" } else { "b" };
        let winner = match winner_raw {
            Some("white") => Some("w"),
            Some("black") => Some("b"),
            _ => None,
        };
        let result = compute_bot_result(bot_color, status, winner);

        let record = GameRecord {
            game_id: self.game_id,
            tc: self.tc,
            result,
            white: self.white,
            black: self.black,
            moves: self.moves,
        };

        // Offload JSON serialization + disk write so concurrent games never stall on I/O
        tokio::task::spawn_blocking(move || {
            if let Err(e) = write_game_record(&record) {
                warn!("[{}] Failed to write game record to games log: {e:#}", record.game_id);
            }
        });
    }
}

fn compute_bot_result(
    bot_color: &'static str,
    status: &str,
    winner: Option<&'static str>,
) -> &'static str {
    if let Some(w) = winner {
        if w == bot_color {
            "w"
        } else {
            "l"
        }
    } else if matches!(status, "aborted" | "noStart" | "unknownFinish" | "error" | "disconnected") {
        "*"
    } else {
        "d"
    }
}

/// Plays a single Lichess game from start to finish using a dedicated UCI engine instance.
pub async fn play_game(
    game_id: String,
    api: LichessClient,
    shared_cfg: SharedConfig,
    my_id: String,
    my_username: String,
    opp_info_tx: mpsc::Sender<(String, String, bool)>,
) {
    let game_url = format!("{}{game_id}", shared_cfg.get().url);
    let mut recorder: Option<GameRecorder> = None;
    match play_game_inner(
        &game_id,
        &game_url,
        &api,
        &shared_cfg,
        &my_id,
        &my_username,
        &opp_info_tx,
        &mut recorder,
    )
    .await
    {
        Ok(()) => {
            if let Some(rec) = recorder.take() {
                rec.finish_and_flush("disconnected", None);
            }
        }
        Err(e) => {
            error!("[{game_id}] Game {game_url} aborted with error: {e:#}");
            if let Some(rec) = recorder.take() {
                rec.finish_and_flush("error", None);
            }
        }
    }
}

async fn play_game_inner(
    game_id: &str,
    game_url: &str,
    api: &LichessClient,
    shared_cfg: &SharedConfig,
    my_id: &str,
    my_username: &str,
    opp_info_tx: &mpsc::Sender<(String, String, bool)>,
    recorder: &mut Option<GameRecorder>,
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
                        clock,
                        initial_fen: fen,
                        white,
                        black,
                        state,
                    } = *full;

                    is_white = white.id.eq_ignore_ascii_case(my_id);
                    let opp_is_bot = if is_white { black.is_bot() } else { white.is_bot() };
                    let white_name = if white.name.is_empty() { "Anonymous" } else { &white.name };
                    let black_name = if black.name.is_empty() { "Anonymous" } else { &black.name };
                    opponent_name = if is_white { black_name.to_string() } else { white_name.to_string() };
                    let _ = opp_info_tx.try_send((game_id.to_string(), opponent_name.clone(), opp_is_bot));
                    initial_fen = fen;

                    if recorder.is_none() {
                        let tc = match clock {
                            Some(c) => format!("{}+{}", c.initial / 1000, c.increment / 1000),
                            None => format!("{}+{}", state.wtime / 1000, state.winc / 1000),
                        };
                        *recorder = Some(GameRecorder::new(
                            game_id,
                            tc,
                            &initial_fen,
                            is_white,
                            PlayerRecord {
                                name: white_name.to_string(),
                                rating: white.rating,
                            },
                            PlayerRecord {
                                name: black_name.to_string(),
                                rating: black.rating,
                            },
                        ));
                    }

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

                    if !sent_hello && state.ply() <= 1 {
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
                if let Some(rec) = recorder.as_mut() {
                    rec.sync_moves(&state);
                }
                let ply = state.ply();
                info!(
                    "--- {game_url} | Game over after {ply} plies: status={} winner={}",
                    state.status,
                    state.winner.as_deref().unwrap_or("draw/none")
                );
                if let Some(rec) = recorder.take() {
                    rec.finish_and_flush(&state.status, state.winner.as_deref());
                }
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

            let ply = state.ply();
            if !is_our_turn(&initial_fen, ply, is_white) || last_ply_played == Some(ply) {
                if let Some(rec) = recorder.as_mut() {
                    rec.sync_moves(&state);
                }
                continue;
            }

            let Some(uci) = engine.as_mut() else {
                continue;
            };

            let cfg = shared_cfg.get();
            let overhead = cfg.games.move_overhead;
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
                initial_fen: &initial_fen,
                moves: &state.moves,
                wtime_ms: wtime,
                btime_ms: btime,
                winc_ms: state.winc,
                binc_ms: state.binc,
            };

            uci.start_search(&params).await?;

            let first_move_cap = tokio::time::sleep(Duration::from_secs(FIRST_MOVE_STOP_SECS));
            tokio::pin!(first_move_cap);
            let mut cap_active = ply <= 1;

            let maybe_search = loop {
                tokio::select! {
                    res = uci.wait_for_bestmove() => {
                        break Some(res?);
                    }
                    _ = &mut first_move_cap, if cap_active => {
                        cap_active = false;
                        warn!(
                            "[{game_id}] Ply {ply} reached {FIRST_MOVE_STOP_SECS}s first-move cap — sending UCI stop to avoid Lichess abort"
                        );
                        let _ = uci.send_stop().await;
                    }
                    maybe_line = rx.recv() => {
                        match maybe_line {
                            Some(Ok(line)) => {
                                if line.is_empty() {
                                    continue;
                                }
                                let Ok(ev) = serde_json::from_str::<GameEvent>(&line) else {
                                    continue;
                                };
                                match ev {
                                    GameEvent::GameState(st) if !st.is_active() => {
                                        let _ = uci.send_stop().await;
                                        if let Some(rec) = recorder.as_mut() {
                                            rec.sync_moves(&st);
                                        }
                                        let end_ply = st.ply();
                                        info!(
                                            "--- {game_url} | Game over during search after {end_ply} plies: status={} winner={}",
                                            st.status,
                                            st.winner.as_deref().unwrap_or("draw/none")
                                        );
                                        if let Some(rec) = recorder.take() {
                                            rec.finish_and_flush(&st.status, st.winner.as_deref());
                                        }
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
                                        break None;
                                    }
                                    GameEvent::ChatLine { username, text, room } => {
                                        let eng_name = uci.engine_name();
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
                                    }
                                    _ => {}
                                }
                            }
                            Some(Err(e)) => {
                                warn!("[{game_id}] Stream interrupted during search: {e:#}");
                                break Some(uci.wait_for_bestmove().await?);
                            }
                            None => {
                                warn!("[{game_id}] Stream closed during search");
                                break Some(uci.wait_for_bestmove().await?);
                            }
                        }
                    }
                }
            };

            let Some(mut search) = maybe_search else {
                break; // Game finished while searching
            };
            let move_res = api.make_move(game_id, &search.best_move).await;

            // All non-critical bookkeeping (opponent move recording, UCI info parsing, console log)
            // runs strictly AFTER the move has already been sent to Lichess.
            if let Some(rec) = recorder.as_mut() {
                rec.sync_moves(&state);
            }
            if let Err(e) = move_res {
                warn!(
                    "[{game_id}] Move {} was not accepted ({e:#}) — waiting for next gameState",
                    search.best_move
                );
                continue;
            }
            search.parse_raw_info();
            if let Some(ref raw_info) = search.raw_info {
                info!(target: "game_move", "[{game_id}] {raw_info}");
            }
            info!(
                target: "game_move",
                "[{game_id}] ply {ply} -> bestmove {} (w={}ms b={}ms)",
                search.best_move, state.wtime, state.btime
            );
            if let Some(rec) = recorder.as_mut() {
                rec.set_pending_search(ply + 1, search.clone());
            }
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

fn fen_white_starts(initial_fen: &str) -> bool {
    if initial_fen == "startpos" {
        true
    } else {
        initial_fen.split_whitespace().nth(1).unwrap_or("w") == "w"
    }
}

fn is_our_turn(initial_fen: &str, ply: usize, is_white: bool) -> bool {
    let white_starts = fen_white_starts(initial_fen);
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
