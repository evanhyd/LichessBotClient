use crate::config::{yaml_value_to_string, EngineConfig};
use anyhow::{anyhow, bail, Context, Result};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tracing::{debug, error, warn};

pub struct UciEngine {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    debug: bool,
    tag: String,
    name: String,
}

#[derive(Debug, Clone)]
pub struct SearchParams {
    pub initial_fen: String,
    pub moves: String,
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
    pub pv: Option<String>,
}

impl SearchResult {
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

        let mut args: Vec<String> = Vec::new();
        for (k, v) in &cfg.engine_options {
            match v {
                Some(val) => {
                    args.push(format!("--{k}"));
                    args.push(yaml_value_to_string(val));
                }
                None => args.push(format!("--{k}")),
            }
        }
        if let Some(spd) = speed {
            args.push("--mode".into());
            args.push(spd.to_lowercase());
        }

        let mut cmd = Command::new(&exe_abs);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if cfg.silence_stderr {
                Stdio::null()
            } else {
                Stdio::piped()
            })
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
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("Failed to open engine stdout"))?,
        );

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
            stdout,
            debug: cfg.debug,
            tag: tag.to_string(),
            name: default_name,
        };

        engine.handshake(cfg).await?;
        Ok(engine)
    }

    async fn send(&mut self, line: &str) -> Result<()> {
        if self.debug {
            debug!("[{}] UCI -> {line}", self.tag);
        }
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn send_batch(&mut self, lines: &[&str]) -> Result<()> {
        for line in lines {
            if self.debug {
                debug!("[{}] UCI -> {line}", self.tag);
            }
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.write_all(b"\n").await?;
        }
        self.stdin.flush().await?;
        Ok(())
    }

    async fn read_line_into(
        &mut self,
        buf: &mut String,
        timeout: Duration,
        last_cmd: &str,
    ) -> Result<()> {
        buf.clear();
        let n = tokio::time::timeout(timeout, self.stdout.read_line(buf))
            .await
            .with_context(|| {
                format!(
                    "[{}] Timed out waiting for UCI engine after: {last_cmd}",
                    self.tag
                )
            })??;
        if n == 0 {
            let status_desc = self.describe_exit_status().await;
            error!(
                "[{}] ENGINE CRASHED / EXITED UNEXPECTEDLY ({status_desc}) | last command: {last_cmd}",
                self.tag
            );
            bail!("UCI engine exited unexpectedly ({status_desc})");
        }
        if self.debug {
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                debug!("[{}] UCI <- {trimmed}", self.tag);
            }
        }
        Ok(())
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
        let mut buf = String::with_capacity(256);
        self.send("uci").await?;
        loop {
            self.read_line_into(&mut buf, Duration::from_secs(15), "uci").await?;
            let line = buf.trim();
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

        self.send_batch(&["ucinewgame", "isready"]).await?;
        loop {
            self.read_line_into(&mut buf, Duration::from_secs(15), "ucinewgame + isready")
                .await?;
            if buf.trim() == "readyok" {
                break;
            }
        }
        Ok(())
    }

    pub async fn new_game(&mut self) -> Result<()> {
        let mut buf = String::with_capacity(64);
        self.send_batch(&["ucinewgame", "isready"]).await?;
        loop {
            self.read_line_into(&mut buf, Duration::from_secs(15), "ucinewgame + isready")
                .await?;
            if buf.trim() == "readyok" {
                return Ok(());
            }
        }
    }

    pub async fn best_move(&mut self, params: &SearchParams) -> Result<SearchResult> {
        let go_cmd = format!(
            "go wtime {} btime {} winc {} binc {}",
            params.wtime_ms, params.btime_ms, params.winc_ms, params.binc_ms
        );
        self.run_search(&params.initial_fen, &params.moves, &go_cmd)
            .await
    }

    pub async fn best_move_movetime(
        &mut self,
        initial_fen: &str,
        moves: &str,
        movetime_ms: u64,
    ) -> Result<SearchResult> {
        let go_cmd = format!("go movetime {movetime_ms}");
        self.run_search(initial_fen, moves, &go_cmd).await
    }

    async fn run_search(
        &mut self,
        initial_fen: &str,
        moves: &str,
        go_cmd: &str,
    ) -> Result<SearchResult> {
        let pos_cmd = if initial_fen == "startpos" {
            if moves.is_empty() {
                "position startpos".to_string()
            } else {
                format!("position startpos moves {moves}")
            }
        } else if moves.is_empty() {
            format!("position fen {initial_fen}")
        } else {
            format!("position fen {initial_fen} moves {moves}")
        };

        let full_ctx = format!("{pos_cmd} | {go_cmd}");

        // Single batched write+flush for minimum pipe latency
        self.send_batch(&[&pos_cmd, go_cmd]).await?;

        let mut buf = String::with_capacity(512);
        let mut last_raw_info = String::with_capacity(512);

        loop {
            self.read_line_into(&mut buf, Duration::from_secs(600), &full_ctx)
                .await?;
            let line = buf.trim();
            if line.starts_with("info ") && (line.contains(" score ") || line.contains(" pv ")) {
                last_raw_info.clear();
                last_raw_info.push_str(line);
            } else if let Some(rest) = line.strip_prefix("bestmove ") {
                let mv = rest
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| anyhow!("Malformed bestmove line: {line}"))?;
                if mv == "(none)" || mv == "0000" {
                    error!(
                        "[{}] Engine returned illegal/empty bestmove ({line}) for: {full_ctx}",
                        self.tag
                    );
                    bail!("Engine returned no legal move: {line}");
                }
                let mut result = SearchResult {
                    best_move: mv.to_string(),
                    ..Default::default()
                };
                // Parse only the final best-move info line once (zero wasted work on intermediate depths)
                if !last_raw_info.is_empty() {
                    parse_uci_info(&last_raw_info, &mut result);
                }
                return Ok(result);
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
        let line = "info depth 18 seldepth 26 score cp 45 nodes 4120000 nps 3322580 time 1240 pv e2e4 e7e5 g1f3";
        let mut res = SearchResult::default();
        parse_uci_info(line, &mut res);
        assert_eq!(res.raw_info.as_deref(), Some(line));
        assert_eq!(res.depth, Some(18));
        assert_eq!(res.seldepth, Some(26));
        assert_eq!(res.score_cp, Some(45));
        assert_eq!(res.nodes, Some(4120000));
        assert_eq!(res.nps, Some(3322580));
        assert_eq!(res.time_ms, Some(1240));
        assert_eq!(res.pv.as_deref(), Some("e2e4 e7e5 g1f3"));

        assert_eq!(
            res.format_chat_eval(true),
            "Eval: +0.45, Depth: 18/26, Nodes: 4.12M, Speed: 3.32M nps, Time: 1240ms"
        );
        // Black POV flips sign to White POV
        assert!(res.format_chat_eval(false).starts_with("Eval: -0.45"));
    }
}
