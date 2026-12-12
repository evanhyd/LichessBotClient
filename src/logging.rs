use crate::uci::SearchResult;
use anyhow::Result;
use chrono::{Local, NaiveDate};
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const AUTO_LOG_DIR: &str = "logs";
const LOG_BUFFER_BYTES: usize = 64 * 1024;
const LOG_FLUSH_THRESHOLD_BYTES: usize = 32 * 1024;
const LOG_FLUSH_INTERVAL: Duration = Duration::from_secs(30);

static GAME_LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

#[derive(Debug, Clone, Serialize)]
pub struct PlayerRecord {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MoveUciInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seldepth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_cp: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_mate: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nodes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashfull: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pv: Option<Vec<String>>,
}

impl From<&SearchResult> for MoveUciInfo {
    fn from(s: &SearchResult) -> Self {
        let pv = s.pv.as_deref().map(|p| {
            p.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<String>>()
        });
        Self {
            depth: s.depth,
            seldepth: s.seldepth,
            score_cp: s.score_cp,
            score_mate: s.score_mate,
            time_ms: s.time_ms,
            nodes: s.nodes,
            nps: s.nps,
            hashfull: s.hashfull,
            pv,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MoveRecord {
    pub ply: usize,
    #[serde(rename = "move")]
    pub uci_move: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_remain_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uci_info: Option<MoveUciInfo>,
}

#[derive(Debug, Clone)]
pub struct GameRecord {
    pub game_id: String,
    pub tc: String,
    pub result: &'static str,
    pub white: PlayerRecord,
    pub black: PlayerRecord,
    pub moves: Vec<MoveRecord>,
}

#[derive(Serialize)]
struct GameHeader<'a> {
    game_id: &'a str,
    tc: &'a str,
    result: &'static str,
    white: &'a PlayerRecord,
    black: &'a PlayerRecord,
}

/// Formats a finished game as compact JSON with the game metadata on line 1,
/// each move on its own single compact line, and closing `]}` on the final line.
pub fn format_game_record(rec: &GameRecord) -> Result<String> {
    let header = GameHeader {
        game_id: &rec.game_id,
        tc: &rec.tc,
        result: rec.result,
        white: &rec.white,
        black: &rec.black,
    };

    let mut out = serde_json::to_string(&header)?;
    out.reserve(rec.moves.len() * 200 + 32);
    // Strip trailing '}' and open the moves array
    out.pop();
    out.push_str(",\"moves\":[");
    if !rec.moves.is_empty() {
        out.push('\n');
        for (idx, mv) in rec.moves.iter().enumerate() {
            let line = serde_json::to_string(mv)?;
            out.push_str(&line);
            if idx + 1 < rec.moves.len() {
                out.push(',');
            }
            out.push('\n');
        }
    }
    out.push_str("]}\n");
    Ok(out)
}

/// Flushes a complete game record once to `logs/games_YYYY_MM_DD.txt` under a lock
/// so concurrent games never interleave.
pub fn write_game_record(rec: &GameRecord) -> Result<()> {
    let formatted = format_game_record(rec)?;
    let filename = format!("games_{}.txt", local_date_stamp());
    let path = Path::new(AUTO_LOG_DIR).join(filename);

    let lock = GAME_LOG_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().expect("game log mutex poisoned");
    fs::create_dir_all(AUTO_LOG_DIR)?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(formatted.as_bytes())?;
    file.flush()?;
    Ok(())
}

pub fn local_date_stamp() -> String {
    Local::now().format("%Y_%m_%d").to_string()
}

enum WriterMode {
    Daily { dir: PathBuf, prefix: String, current_date: Option<NaiveDate> },
    Fixed(PathBuf),
}

/// Buffered file writer for `logs/logs_YYYY_MM_DD.txt` (or an explicit `--logfile` path).
/// Accumulates log bytes in a 64 KB RAM buffer and flushes periodically (every 30s or 32 KB)
/// and on drop, avoiding per-line disk I/O.
pub struct DailyBufferedWriter {
    mode: WriterMode,
    writer: Option<BufWriter<File>>,
    last_flush: Instant,
}

impl DailyBufferedWriter {
    pub fn daily(dir: impl Into<PathBuf>, prefix: impl Into<String>) -> Self {
        Self {
            mode: WriterMode::Daily {
                dir: dir.into(),
                prefix: prefix.into(),
                current_date: None,
            },
            writer: None,
            last_flush: Instant::now(),
        }
    }

    pub fn fixed(path: impl Into<PathBuf>) -> Self {
        Self {
            mode: WriterMode::Fixed(path.into()),
            writer: None,
            last_flush: Instant::now(),
        }
    }

    fn ensure_writer(&mut self) -> io::Result<&mut BufWriter<File>> {
        match &mut self.mode {
            WriterMode::Daily {
                dir,
                prefix,
                current_date,
            } => {
                let today = Local::now().date_naive();
                if self.writer.is_none() || *current_date != Some(today) {
                    if let Some(mut old) = self.writer.take() {
                        let _ = old.flush();
                    }
                    fs::create_dir_all(&*dir)?;
                    let stamp = today.format("%Y_%m_%d");
                    let path = dir.join(format!("{prefix}_{stamp}.txt"));
                    let file = OpenOptions::new().create(true).append(true).open(path)?;
                    self.writer = Some(BufWriter::with_capacity(LOG_BUFFER_BYTES, file));
                    *current_date = Some(today);
                    self.last_flush = Instant::now();
                }
            }
            WriterMode::Fixed(path) => {
                if self.writer.is_none() {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            fs::create_dir_all(parent)?;
                        }
                    }
                    let file = OpenOptions::new().create(true).append(true).open(&*path)?;
                    self.writer = Some(BufWriter::with_capacity(LOG_BUFFER_BYTES, file));
                    self.last_flush = Instant::now();
                }
            }
        }
        Ok(self.writer.as_mut().expect("writer initialized"))
    }
}

impl Write for DailyBufferedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let should_flush_time = self.last_flush.elapsed() >= LOG_FLUSH_INTERVAL;
        let w = self.ensure_writer()?;
        let n = w.write(buf)?;
        if should_flush_time || w.buffer().len() >= LOG_FLUSH_THRESHOLD_BYTES {
            w.flush()?;
            self.last_flush = Instant::now();
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Throttle flushes triggered by tracing_appender after every event so writes stay buffered
        if self.last_flush.elapsed() >= LOG_FLUSH_INTERVAL {
            if let Some(w) = self.writer.as_mut() {
                w.flush()?;
                self.last_flush = Instant::now();
            }
        }
        Ok(())
    }
}

impl Drop for DailyBufferedWriter {
    fn drop(&mut self) {
        if let Some(w) = self.writer.as_mut() {
            let _ = w.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_game_record_as_valid_json_with_one_move_per_line() {
        let rec = GameRecord {
            game_id: "E5SXVxG9".into(),
            tc: "180+2".into(),
            result: "w",
            white: PlayerRecord {
                name: "OppBot".into(),
                rating: Some(2710),
            },
            black: PlayerRecord {
                name: "KittyEngineV5".into(),
                rating: Some(2735),
            },
            moves: vec![
                MoveRecord {
                    ply: 1,
                    uci_move: "e2e4".into(),
                    time_remain_ms: Some(180000),
                    uci_info: None,
                },
                MoveRecord {
                    ply: 2,
                    uci_move: "e7e5".into(),
                    time_remain_ms: Some(178450),
                    uci_info: Some(MoveUciInfo {
                        depth: Some(25),
                        seldepth: Some(39),
                        score_cp: Some(-43),
                        score_mate: None,
                        time_ms: Some(10570),
                        nodes: Some(11437670),
                        nps: Some(1082082),
                        hashfull: Some(277),
                        pv: Some(vec!["e7e5".into(), "g1f3".into(), "b8c6".into()]),
                    }),
                },
            ],
        };

        let formatted = format_game_record(&rec).expect("should format");
        let lines: Vec<&str> = formatted.lines().collect();
        // Line 0: header + "moves":[, Line 1: move 1, Line 2: move 2, Line 3: ]}
        assert_eq!(lines.len(), 4);
        assert!(lines[1].contains("\"ply\":1") && !lines[1].contains("\"uci_info\""));
        assert!(lines[2].contains("\"ply\":2") && lines[2].contains("\"hashfull\":277"));

        let parsed: serde_json::Value =
            serde_json::from_str(&formatted).expect("formatted block must be valid JSON");
        assert_eq!(parsed["game_id"], "E5SXVxG9");
        assert_eq!(parsed["tc"], "180+2");
        assert_eq!(parsed["result"], "w");
        assert_eq!(parsed["moves"][1]["uci_info"]["pv"][0], "e7e5");
    }
}
