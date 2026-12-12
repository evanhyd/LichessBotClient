use crate::api::{ApiError, LichessClient};
use crate::config::SharedConfig;
use crate::logging::{local_date_stamp, MoveUciInfo, AUTO_LOG_DIR};
use crate::models::{PuzzleEntry, PuzzleSolutionSubmit};
use crate::uci::UciEngine;
use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use shakmaty::fen::Fen;
use shakmaty::san::SanPlus;
use shakmaty::uci::UciMove;
use shakmaty::{Chess, EnPassantMode, Position};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use tracing::{error, info, warn};

#[derive(Serialize)]
struct FailedPuzzleRecord<'a> {
    puzzle_id: &'a str,
    url: &'a str,
    rating: i32,
    themes: &'a [String],
    step: usize,
    fen: &'a str,
    expected: &'a str,
    actual: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    uci_info: Option<&'a MoveUciInfo>,
}

struct FailureDetail {
    step: usize,
    fen: String,
    expected: String,
    actual: String,
    uci_info: Option<MoveUciInfo>,
}

/// Runs the bot in puzzle-only mode: fetches puzzle batches from Lichess, solves them with
/// a fixed `movetime_ms` constraint using a reused UCI engine, and submits results.
pub async fn run_puzzle_mode(api: LichessClient, shared_cfg: SharedConfig) -> Result<()> {
    let init_cfg = shared_cfg.get();
    let pcfg = &init_cfg.puzzle;
    info!(
        "Mode: PUZZLE-ONLY | angle={} difficulty={} movetime={}ms batch={} rated={}",
        pcfg.angle, pcfg.difficulty, pcfg.movetime_ms, pcfg.batch_size, pcfg.rated
    );

    let mut engine = UciEngine::spawn(&init_cfg.engine, Some("puzzle"), "puzzle-engine").await?;

    let mut total_solved: u64 = 0;
    let mut total_failed: u64 = 0;
    let mut current_batch: Vec<PuzzleEntry> = Vec::new();

    loop {
        let cfg = shared_cfg.get();
        let pcfg = &cfg.puzzle;

        if current_batch.is_empty() {
            match api
                .get_puzzle_batch(&pcfg.angle, pcfg.batch_size, &pcfg.difficulty)
                .await
            {
                Ok(resp) => {
                    if let Some(g) = resp.glicko {
                        info!("Current puzzle rating: {:.0} (RD {:.1})", g.rating, g.deviation);
                    }
                    if resp.puzzles.is_empty() {
                        warn!("Lichess returned an empty puzzle batch; waiting 15s...");
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(15)) => continue,
                            _ = tokio::signal::ctrl_c() => break,
                        }
                    }
                    current_batch = resp.puzzles;
                }
                Err(ApiError::RateLimited { retry_after }) => {
                    warn!("Puzzle API rate-limited (429), sleeping {}s...", retry_after.as_secs());
                    tokio::select! {
                        _ = tokio::time::sleep(retry_after) => continue,
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
                Err(ApiError::Other(e)) => {
                    warn!("Failed to fetch puzzle batch: {e:#}. Retrying in 10s...");
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(10)) => continue,
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
            }
        }

        let mut results_to_submit: Vec<PuzzleSolutionSubmit> = Vec::with_capacity(current_batch.len());
        let mut interrupted = false;

        for entry in current_batch.drain(..) {
            let live_cfg = shared_cfg.get();
            let live_pcfg = &live_cfg.puzzle;
            let puzzle_url = format!("{}training/{}", live_cfg.url, entry.puzzle.id);

            let (solved, failure) = match solve_single_puzzle(&mut engine, &entry, live_pcfg.movetime_ms).await {
                Ok(None) => (true, None),
                Ok(Some(detail)) => (false, Some(detail)),
                Err(e) => {
                    error!("[puzzle:{}] Error solving {puzzle_url}: {e:#}", entry.puzzle.id);
                    engine.quit().await;
                    engine = UciEngine::spawn(&live_cfg.engine, Some("puzzle"), "puzzle-engine")
                        .await?;
                    let crash_fen = replay_pgn_to_ply(&entry.game.pgn, entry.puzzle.initial_ply)
                        .map(|(p, _)| Fen::from_position(p, EnPassantMode::Legal).to_string())
                        .unwrap_or_else(|_| "unknown".into());
                    let detail = FailureDetail {
                        step: 1,
                        fen: crash_fen,
                        expected: entry.puzzle.solution.first().cloned().unwrap_or_default(),
                        actual: format!("ERROR: {e:#}"),
                        uci_info: None,
                    };
                    (false, Some(detail))
                }
            };

            if let Some(ref detail) = failure {
                if let Err(e) = append_failed_puzzle_log(&puzzle_url, &entry, detail) {
                    warn!("Could not write failed puzzle log: {e:#}");
                }
            }

            if solved {
                total_solved += 1;
            } else {
                total_failed += 1;
            }
            let total = total_solved + total_failed;
            let pct = (total_solved as f64 / total as f64) * 100.0;
            info!(
                "[puzzle:{}] {} | rating={} | themes=[{}] | session={}/{} ({:.1}%) | {puzzle_url}",
                entry.puzzle.id,
                if solved { "PASS" } else { "FAIL" },
                entry.puzzle.rating,
                entry.puzzle.themes.join(","),
                total_solved,
                total,
                pct
            );

            results_to_submit.push(PuzzleSolutionSubmit {
                id: entry.puzzle.id,
                win: solved,
                rated: live_pcfg.rated,
            });

            if live_pcfg.delay_ms > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(live_pcfg.delay_ms)) => {}
                    _ = tokio::signal::ctrl_c() => {
                        interrupted = true;
                        break;
                    }
                }
            }
        }

        if !results_to_submit.is_empty() {
            let live_cfg = shared_cfg.get();
            let live_pcfg = &live_cfg.puzzle;
            let next_nb = if interrupted { 0 } else { live_pcfg.batch_size };
            match api
                .submit_puzzle_batch(
                    &live_pcfg.angle,
                    next_nb.max(1),
                    &live_pcfg.difficulty,
                    results_to_submit,
                )
                .await
            {
                Ok(resp) => {
                    if let Some(g) = resp.glicko {
                        info!("Updated puzzle rating: {:.0} (RD {:.1})", g.rating, g.deviation);
                    }
                    if !interrupted {
                        current_batch = resp.puzzles;
                    }
                }
                Err(ApiError::RateLimited { retry_after }) => {
                    warn!("Puzzle submit rate-limited (429), sleeping {}s...", retry_after.as_secs());
                    tokio::select! {
                        _ = tokio::time::sleep(retry_after) => {}
                        _ = tokio::signal::ctrl_c() => break,
                    }
                }
                Err(ApiError::Other(e)) => {
                    warn!("Failed to submit puzzle batch: {e:#}");
                }
            }
        }

        if interrupted {
            info!("Ctrl-C received. Stopping puzzle mode...");
            break;
        }
    }

    engine.quit().await;
    Ok(())
}

/// Solves a single puzzle. Returns `Ok(None)` on pass, or `Ok(Some(FailureDetail))` on mismatch.
async fn solve_single_puzzle(
    engine: &mut UciEngine,
    entry: &PuzzleEntry,
    movetime_ms: u64,
) -> Result<Option<FailureDetail>> {
    let (mut pos, mut uci_moves) = replay_pgn_to_ply(&entry.game.pgn, entry.puzzle.initial_ply)?;
    let start_fen = Fen::from_position(pos.clone(), EnPassantMode::Legal).to_string();
    info!(
        "[puzzle:{}] start | rating={} | fen={start_fen}",
        entry.puzzle.id, entry.puzzle.rating
    );
    engine.new_game().await?;

    let solution = &entry.puzzle.solution;
    if solution.is_empty() {
        return Ok(None);
    }

    let mut idx = 0;
    while idx < solution.len() {
        let step = idx / 2 + 1;
        let expected = &solution[idx];
        let step_fen = Fen::from_position(pos.clone(), EnPassantMode::Legal).to_string();
        let moves_str = uci_moves.join(" ");
        let mut search = engine
            .best_move_movetime("startpos", &moves_str, movetime_ms)
            .await?;

        if let Some(ref raw_info) = search.raw_info {
            info!("[puzzle:{}] step {step} | fen={step_fen} | {raw_info}", entry.puzzle.id);
        }

        let is_exact = search.best_move.eq_ignore_ascii_case(expected);
        let is_alt_mate = !is_exact && is_immediate_checkmate(&pos, &search.best_move);

        if !is_exact && !is_alt_mate {
            warn!(
                "[puzzle:{}] MISMATCH at step {step}: engine played {}, expected {expected} | fen={step_fen}",
                entry.puzzle.id, search.best_move
            );
            search.parse_raw_info();
            let uci_info = search.raw_info.as_ref().map(|_| MoveUciInfo::from(&search));
            return Ok(Some(FailureDetail {
                step,
                fen: step_fen,
                expected: expected.clone(),
                actual: search.best_move,
                uci_info,
            }));
        }

        let got = search.best_move.as_str();

        let uci_mv: UciMove = got.parse().with_context(|| format!("Invalid UCI move {got}"))?;
        let chess_mv = uci_mv.to_move(&pos).with_context(|| format!("Illegal move {got}"))?;
        pos = pos.play(&chess_mv)?;
        uci_moves.push(got.to_string());

        if is_alt_mate {
            return Ok(None);
        }

        if idx + 1 < solution.len() {
            let reply = &solution[idx + 1];
            let reply_uci: UciMove = reply
                .parse()
                .with_context(|| format!("Invalid reply UCI {reply}"))?;
            let reply_mv = reply_uci
                .to_move(&pos)
                .with_context(|| format!("Illegal reply move {reply}"))?;
            pos = pos.play(&reply_mv)?;
            uci_moves.push(reply.clone());
        }

        idx += 2;
    }

    Ok(None)
}

fn append_failed_puzzle_log(
    puzzle_url: &str,
    entry: &PuzzleEntry,
    detail: &FailureDetail,
) -> Result<()> {
    fs::create_dir_all(AUTO_LOG_DIR)?;
    let path = Path::new(AUTO_LOG_DIR).join(format!("puzzles_{}.txt", local_date_stamp()));
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;

    let record = FailedPuzzleRecord {
        puzzle_id: &entry.puzzle.id,
        url: puzzle_url,
        rating: entry.puzzle.rating,
        themes: &entry.puzzle.themes,
        step: detail.step,
        fen: &detail.fen,
        expected: &detail.expected,
        actual: &detail.actual,
        uci_info: detail.uci_info.as_ref(),
    };
    let json_line = serde_json::to_string(&record)?;
    writeln!(file, "{json_line}")?;
    Ok(())
}

/// Replays space-separated SAN moves from `pgn` through `initial_ply` (inclusive) and returns
/// the resulting `Chess` position and the list of UCI move strings played so far.
pub fn replay_pgn_to_ply(pgn: &str, initial_ply: usize) -> Result<(Chess, Vec<String>)> {
    let mut pos = Chess::default();
    let mut uci_moves = Vec::with_capacity(initial_ply + 1);

    for (ply, token) in pgn.split_whitespace().take(initial_ply + 1).enumerate() {
        let san_plus = SanPlus::from_ascii(token.as_bytes())
            .map_err(|e| anyhow!("Failed to parse SAN token '{token}' at ply {ply}: {e}"))?;
        let mv = san_plus
            .san
            .to_move(&pos)
            .map_err(|e| anyhow!("Illegal SAN move '{token}' at ply {ply}: {e}"))?;
        uci_moves.push(mv.to_uci(pos.castles().mode()).to_string());
        pos = pos.play(&mv)?;
    }

    Ok((pos, uci_moves))
}

/// Returns true if playing `uci_str` in `pos` delivers immediate checkmate (accepted by Lichess).
pub fn is_immediate_checkmate(pos: &Chess, uci_str: &str) -> bool {
    let Ok(uci_mv) = uci_str.parse::<UciMove>() else {
        return false;
    };
    let Ok(mv) = uci_mv.to_move(pos) else {
        return false;
    };
    pos.clone().play(&mv).is_ok_and(|next| next.is_checkmate())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_lichess_pgn_with_checks_and_castling() {
        let pgn = "e4 e5 Nf3 Nc6 Bb5 a6 Ba4 Nf6 O-O Be7 Re1 b5 Bb3 d6 c3 O-O h3 Na5 Bc2 c5 d4 Qc7";
        let (pos, uci) = replay_pgn_to_ply(pgn, 8).expect("pgn replay should succeed");
        assert_eq!(uci.len(), 9);
        assert_eq!(uci[0], "e2e4");
        assert_eq!(uci[8], "e1g1"); // O-O
        assert_eq!(pos.turn(), shakmaty::Color::Black);
    }

    #[test]
    fn detects_alternative_mate_in_one() {
        let (pos, _) = replay_pgn_to_ply("f3 e5 g4", 2).unwrap();
        assert!(is_immediate_checkmate(&pos, "d8h4"));
        assert!(!is_immediate_checkmate(&pos, "d8e7"));
    }

    #[test]
    fn formats_fen_at_failure_position() {
        let (pos, _) = replay_pgn_to_ply("e4 e5", 1).unwrap();
        let fen = Fen::from_position(pos, EnPassantMode::Legal).to_string();
        assert_eq!(fen, "rnbqkbnr/pppp1ppp/8/4p3/4P3/8/PPPP1PPP/RNBQKBNR w KQkq - 0 2");
    }
}
