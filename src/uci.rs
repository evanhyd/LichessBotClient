use crate::config::{yaml_value_to_string, EngineConfig};
use anyhow::{anyhow, bail, Context, Result};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tracing::{debug, error, warn};

pub struct UciEngine {
    child: Child,
    stdin: ChildStdin,
    stdout_lines: Lines<BufReader<ChildStdout>>,
    tag: String,
    name: String,
    write_buf: String,
    last_raw_info: String,
}

#[derive(Debug, Clone, Copy)]
pub struct SearchParams<'a> {
    pub initial_fen: &'a str,
    pub moves: &'a str,
    pub wtime_ms: u64,
    pub btime_ms: u64,
    pub winc_ms: u64,
    pub binc_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub best_move: String,
    /// Raw final UCI `info` line for the best move (e.g. `info depth 21 seldepth 34 ... pv ...`).
    pub raw_info: Option<String>,
    pub depth: Option<u32>,
    pub seldepth: Option<u32>,
    pub score_cp: Option<i32>,
    pub score_mate: Option<i32>,
    pub nodes: Option<u64>,
    pub nps: Option<u64>,
    pub time_ms: Option<u64>,
    pub hashfull: Option<u32>,
    pub pv: Option<String>,
}

impl SearchResult {
    /// Parses `raw_info` into structured UCI fields (`depth`, `score_cp`, `pv`, etc.).
    /// Call this *after* sending the move to Lichess so parsing adds zero latency to the move.
    pub fn parse_raw_info(&mut self) {
        if let Some(raw) = self.raw_info.clone() {
            parse_uci_info(&raw, self);
        }
    }

    /// Formats a compact human-readable summary for Lichess `!eval` chat replies (White POV).
    pub fn format_chat_eval(&self, bot_is_white: bool) -> String {
        let sign = if bot_is_white { 1 } else { -1 };
        let mut parts = Vec::new();

        if let Some(mate) = self.score_mate {
            let m = mate * sign;
            parts.push(format!("Eval: #{}", if m > 0 { format!("+{m}") } else { format!("{m}") }));
        } else if let Some(cp) = self.score_cp {
            let val = (cp * sign) as f64 / 100.0;
            parts.push(format!("Eval: {val:+.2}"));
        }

        if let Some(d) = self.depth {
            if let Some(sd) = self.seldepth {
                parts.push(format!("Depth: {d}/{sd}"));
            } else {
                parts.push(format!("Depth: {d}"));
            }
        }
        if let Some(n) = self.nodes {
            parts.push(format!("Nodes: {}", format_compact(n)));
        }
        if let Some(nps) = self.nps {
            parts.push(format!("Speed: {} nps", format_compact(nps)));
        }
        if let Some(t) = self.time_ms {
            parts.push(format!("Time: {t}ms"));
        }

        if parts.is_empty() {
            "No evaluation available yet.".into()
        } else {
            parts.join(", ")
        }
    }
}

fn format_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

impl UciEngine {
    pub fn engine_name(&self) -> &str {
        &self.name
    }

    pub async fn spawn(cfg: &EngineConfig, speed: Option<&str>, tag: &str) -> Result<Self> {
        let exe_path = PathBuf::from(&cfg.path);
        let exe_abs = std::fs::canonicalize(&exe_path)
            .with_context(|| format!("Engine binary not found at {}", exe_path.display()))?;

        let args = cfg.flags_for(speed);

        let mut cmd = Command::new(&exe_abs);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(parent) = exe_abs.parent() {
            cmd.current_dir(parent);
        }

        debug!("[{tag}] Spawning UCI engine: {} {:?}", exe_abs.display(), args);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn UCI engine {}", exe_abs.display()))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Failed to open engine stdin"))?;
        let stdout_lines = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("Failed to open engine stdout"))?,
        )
        .lines();

        // Capture engine stderr into the log file & console so crashes/assertions are always recorded
        if let Some(stderr) = child.stderr.take() {
            let err_tag = tag.to_string();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                warn!("[{err_tag}] ENGINE STDERR: {trimmed}");
                            }
                        }
                    }
                }
            });
        }

        let default_name = exe_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cfg.path)
            .to_string();

        let mut engine = Self {
            child,
            stdin,
            stdout_lines,
            tag: tag.to_string(),
            name: default_name,
            write_buf: String::with_capacity(2048),
            last_raw_info: String::with_capacity(1024),
        };

        engine.handshake(cfg).await?;
        Ok(engine)
    }

    async fn send(&mut self, line: &str) -> Result<()> {
        self.send_batch(&[line]).await
    }

    async fn send_batch(&mut self, lines: &[&str]) -> Result<()> {
        for line in lines {
            debug!("[{}] UCI -> {line}", self.tag);
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.write_all(b"\n").await?;
        }
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_line_timeout(&mut self, timeout: Duration, last_cmd: &str) -> Result<String> {
        let maybe_line = tokio::time::timeout(timeout, self.stdout_lines.next_line())
            .await
            .with_context(|| {
                format!(
                    "[{}] Timed out waiting for UCI engine after: {last_cmd}",
                    self.tag
                )
            })??;
        let Some(line) = maybe_line else {
            let status_desc = self.describe_exit_status().await;
            error!(
                "[{}] ENGINE CRASHED / EXITED UNEXPECTEDLY ({status_desc}) | last command: {last_cmd}",
                self.tag
            );
            bail!("UCI engine exited unexpectedly ({status_desc})");
        };
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            debug!("[{}] UCI <- {trimmed}", self.tag);
        }
        Ok(line)
    }

    async fn describe_exit_status(&mut self) -> String {
        match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(Ok(status)) => match status.code() {
                Some(code) => format!("exit code {code} (0x{:08X})", code as u32),
                None => format!("terminated: {status}"),
            },
            Ok(Err(e)) => format!("wait error: {e}"),
            Err(_) => "still running / hung on EOF".into(),
        }
    }

    async fn handshake(&mut self, cfg: &EngineConfig) -> Result<()> {
        self.send("uci").await?;
        loop {
            let raw = self.read_line_timeout(Duration::from_secs(15), "uci").await?;
            let line = raw.trim();
            if let Some(id_name) = line.strip_prefix("id name ") {
                self.name = id_name.trim().to_string();
            } else if line == "uciok" {
                break;
            }
        }

        for (k, v) in &cfg.uci_options {
            let val = yaml_value_to_string(v);
            self.send(&format!("setoption name {k} value {val}")).await?;
        }

        self.new_game().await
    }

    pub async fn new_game(&mut self) -> Result<()> {
        self.send_batch(&["ucinewgame", "isready"]).await?;
        loop {
            let raw = self
                .read_line_timeout(Duration::from_secs(15), "ucinewgame + isready")
                .await?;
            if raw.trim() == "readyok" {
                return Ok(());
            }
        }
    }

    /// Sends `position ...` + `go ...` in a single batched write+flush without waiting for `bestmove`.
    /// Follow with `wait_for_bestmove()` (which is cancel-safe for `tokio::select!`).
    pub async fn start_search(&mut self, params: &SearchParams<'_>) -> Result<()> {
        self.write_buf.clear();
        write_position_cmd(&mut self.write_buf, params.initial_fen, params.moves);
        let _ = writeln!(
            self.write_buf,
            "go wtime {} btime {} winc {} binc {}",
            params.wtime_ms, params.btime_ms, params.winc_ms, params.binc_ms
        );
        self.flush_search_cmd().await
    }

    /// Sends UCI `stop` immediately so the engine halts search and emits `bestmove`.
    pub async fn send_stop(&mut self) -> Result<()> {
        debug!("[{}] UCI -> stop", self.tag);
        self.stdin.write_all(b"stop\n").await?;
        self.stdin.flush().await?;
        Ok(())
    }

    pub async fn best_move_movetime(
        &mut self,
        initial_fen: &str,
        moves: &str,
        movetime_ms: u64,
    ) -> Result<SearchResult> {
        self.write_buf.clear();
        write_position_cmd(&mut self.write_buf, initial_fen, moves);
        let _ = writeln!(self.write_buf, "go movetime {movetime_ms}");
        self.flush_search_cmd().await?;
        self.wait_for_bestmove().await
    }

    async fn flush_search_cmd(&mut self) -> Result<()> {
        debug!("[{}] UCI -> {}", self.tag, self.write_buf.trim_end());
        self.stdin.write_all(self.write_buf.as_bytes()).await?;
        self.stdin.flush().await?;
        self.last_raw_info.clear();
        Ok(())
    }

    /// Cancel-safe wait for `bestmove` after `start_search`.
    /// Safe to poll inside `tokio::select!` alongside game-stream events or timers.
    pub async fn wait_for_bestmove(&mut self) -> Result<SearchResult> {
        loop {
            let read_res =
                tokio::time::timeout(Duration::from_secs(600), self.stdout_lines.next_line()).await;
            let maybe_line = match read_res {
                Ok(Ok(l)) => l,
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => {
                    let ctx = self.write_buf.trim_end().replace('\n', " | ");
                    bail!("[{}] Timed out waiting for UCI engine after: {ctx}", self.tag);
                }
            };
            let Some(raw) = maybe_line else {
                let ctx = self.write_buf.trim_end().replace('\n', " | ");
                let status_desc = self.describe_exit_status().await;
                error!(
                    "[{}] ENGINE CRASHED / EXITED UNEXPECTEDLY ({status_desc}) | last command: {ctx}",
                    self.tag
                );
                bail!("UCI engine exited unexpectedly ({status_desc})");
            };
            let line = raw.trim();
            if line.starts_with("info ") && (line.contains(" score ") || line.contains(" pv ")) {
                self.last_raw_info.clear();
                self.last_raw_info.push_str(line);
            } else if let Some(rest) = line.strip_prefix("bestmove ") {
                let mv = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| anyhow!("Malformed bestmove line: {line}"))?;
                if mv == "(none)" || mv == "0000" {
                    let ctx = self.write_buf.trim_end().replace('\n', " | ");
                    error!(
                        "[{}] Engine returned illegal/empty bestmove ({line}) for: {ctx}",
                        self.tag
                    );
                    bail!("Engine returned no legal move: {line}");
                }
                // Return immediately without parsing info line — caller parses AFTER sending move
                let raw_info = if self.last_raw_info.is_empty() {
                    None
                } else {
                    Some(self.last_raw_info.clone())
                };
                return Ok(SearchResult {
                    best_move: mv.to_string(),
                    raw_info,
                    ..Default::default()
                });
            }
        }
    }

    pub async fn quit(mut self) {
        let _ = self.send("quit").await;
        match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                warn!("[{}] Engine did not exit on 'quit', killing process", self.tag);
                let _ = self.child.kill().await;
            }
        }
    }
}

fn write_position_cmd(buf: &mut String, initial_fen: &str, moves: &str) {
    if initial_fen == "startpos" {
        buf.push_str("position startpos");
    } else {
        buf.push_str("position fen ");
        buf.push_str(initial_fen);
    }
    if !moves.is_empty() {
        buf.push_str(" moves ");
        buf.push_str(moves);
    }
    buf.push('\n');
}

fn parse_uci_info(line: &str, out: &mut SearchResult) {
    let mut iter = line.split_whitespace();
    let _ = iter.next(); // skip "info"
    while let Some(tok) = iter.next() {
        match tok {
            "depth" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.depth = Some(v);
                }
            }
            "seldepth" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.seldepth = Some(v);
                }
            }
            "score" => {
                if let (Some(kind), Some(val)) = (iter.next(), iter.next()) {
                    match kind {
                        "cp" => {
                            if let Ok(cp) = val.parse::<i32>() {
                                out.score_cp = Some(cp);
                                out.score_mate = None;
                            }
                        }
                        "mate" => {
                            if let Ok(m) = val.parse::<i32>() {
                                out.score_mate = Some(m);
                                out.score_cp = None;
                            }
                        }
                        _ => {}
                    }
                }
            }
            "nodes" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.nodes = Some(v);
                }
            }
            "nps" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.nps = Some(v);
                }
            }
            "time" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.time_ms = Some(v);
                }
            }
            "hashfull" => {
                if let Some(v) = iter.next().and_then(|s| s.parse().ok()) {
                    out.hashfull = Some(v);
                }
            }
            "pv" => {
                let pv: Vec<&str> = iter.collect();
                if !pv.is_empty() {
                    out.pv = Some(pv.join(" "));
                }
                break;
            }
            _ => {}
        }
    }
    out.raw_info = Some(line.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uci_info_line_and_formats_eval() {
        let line = "info depth 18 seldepth 26 score cp 45 nodes 4120000 nps 3322580 time 1240 hashfull 277 pv e2e4 e7e5 g1f3";
        let mut res = SearchResult::default();
        parse_uci_info(line, &mut res);
        assert_eq!(res.raw_info.as_deref(), Some(line));
        assert_eq!(res.depth, Some(18));
        assert_eq!(res.seldepth, Some(26));
        assert_eq!(res.score_cp, Some(45));
        assert_eq!(res.nodes, Some(4120000));
        assert_eq!(res.nps, Some(3322580));
        assert_eq!(res.time_ms, Some(1240));
        assert_eq!(res.hashfull, Some(277));
        assert_eq!(res.pv.as_deref(), Some("e2e4 e7e5 g1f3"));

        assert_eq!(
            res.format_chat_eval(true),
            "Eval: +0.45, Depth: 18/26, Nodes: 4.12M, Speed: 3.32M nps, Time: 1240ms"
        );
        // Black POV flips sign to White POV
        assert!(res.format_chat_eval(false).starts_with("Eval: -0.45"));
    }
}
