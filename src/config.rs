use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tracing::{info, warn};

const CONFIG_RELOAD_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Deserialize)]
pub struct BotConfig {
    pub token: String,
    #[serde(default = "default_url")]
    pub url: String,
    pub engine: EngineConfig,
    #[serde(default)]
    pub games: GamesConfig,
    #[serde(default)]
    pub greeting: GreetingConfig,
    #[serde(default)]
    pub chat: ChatConfig,
    #[serde(default)]
    pub puzzle: PuzzleConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EngineConfig {
    #[serde(default = "default_engine_path")]
    pub path: String,
    /// Per-speed raw CLI flags (e.g. `bullet: ["--type", "nnue", "--mode", "bullet"]`, `default: [...]`).
    #[serde(default)]
    pub flags: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub uci_options: BTreeMap<String, serde_yaml::Value>,
}

impl EngineConfig {
    /// Returns the raw CLI flags configured for `speed` (lowercased), falling back to `default`.
    pub fn flags_for(&self, speed: Option<&str>) -> &[String] {
        if let Some(spd) = speed {
            let key = spd.to_lowercase();
            if let Some(f) = self.flags.get(&key) {
                return f.as_slice();
            }
        }
        self.flags
            .get("default")
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GamesConfig {
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_reserved_humans")]
    pub reserved_for_humans: usize,
    #[serde(default = "default_move_overhead")]
    pub move_overhead: u64,
    #[serde(default = "default_max_per_user")]
    pub max_per_user: usize,

    // Opponents & ELO limits (`None` = no ELO limit)
    #[serde(default = "default_true")]
    pub accept_human: bool,
    #[serde(default)]
    pub human_elo_range: Option<i32>,
    #[serde(default)]
    pub human_must_be_rated: bool,

    #[serde(default = "default_true")]
    pub accept_bot: bool,
    #[serde(default = "default_bot_elo_range")]
    pub bot_elo_range: Option<i32>,
    #[serde(default = "default_true")]
    pub bot_must_be_rated: bool,

    // Time controls & variants
    #[serde(default = "default_variants")]
    pub variants: Vec<String>,
    #[serde(default = "default_time_controls")]
    pub time_controls: Vec<String>,
    #[serde(default)]
    pub min_base: u64,
    #[serde(default = "default_max_base")]
    pub max_base: u64,
    #[serde(default = "default_min_increment")]
    pub min_increment: u64,
    #[serde(default = "default_max_increment")]
    pub max_increment: u64,

    // Outgoing bot matchmaking
    #[serde(default = "default_true")]
    pub auto_matchmaking: bool,
    #[serde(default = "default_true")]
    pub seek_during_games: bool,
    #[serde(default = "default_rating_preference")]
    pub rating_preference: String,
    #[serde(default)]
    pub speed_distribution: SpeedDistribution,
    #[serde(default)]
    pub matchmaking_time_controls: MatchmakingTimeControls,

    #[serde(default)]
    pub block_list: Vec<String>,
    #[serde(default)]
    pub allow_list: Vec<String>,
}

impl Default for GamesConfig {
    fn default() -> Self {
        Self {
            concurrency: default_concurrency(),
            reserved_for_humans: default_reserved_humans(),
            move_overhead: default_move_overhead(),
            max_per_user: default_max_per_user(),
            accept_human: true,
            human_elo_range: None,
            human_must_be_rated: false,
            accept_bot: true,
            bot_elo_range: default_bot_elo_range(),
            bot_must_be_rated: true,
            variants: default_variants(),
            time_controls: default_time_controls(),
            min_base: 0,
            max_base: default_max_base(),
            min_increment: default_min_increment(),
            max_increment: default_max_increment(),
            auto_matchmaking: true,
            seek_during_games: true,
            rating_preference: default_rating_preference(),
            speed_distribution: SpeedDistribution::default(),
            matchmaking_time_controls: MatchmakingTimeControls::default(),
            block_list: Vec::new(),
            allow_list: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GreetingConfig {
    #[serde(default)]
    pub hello: String,
    #[serde(default)]
    pub goodbye: String,
    #[serde(default)]
    pub hello_spectators: String,
    #[serde(default)]
    pub goodbye_spectators: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChatConfig {
    #[serde(default)]
    pub expose_eval_to_opponent: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpeedDistribution {
    #[serde(default = "default_bullet_weight")]
    pub bullet: u32,
    #[serde(default = "default_blitz_weight")]
    pub blitz: u32,
    #[serde(default = "default_rapid_weight")]
    pub rapid: u32,
    #[serde(default = "default_classical_weight")]
    pub classical: u32,
}

impl Default for SpeedDistribution {
    fn default() -> Self {
        Self {
            bullet: default_bullet_weight(),
            blitz: default_blitz_weight(),
            rapid: default_rapid_weight(),
            classical: default_classical_weight(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MatchmakingTimeControls {
    #[serde(default = "default_mm_bullet")]
    pub bullet: Vec<String>,
    #[serde(default = "default_mm_blitz")]
    pub blitz: Vec<String>,
    #[serde(default = "default_mm_rapid")]
    pub rapid: Vec<String>,
    #[serde(default = "default_mm_classical")]
    pub classical: Vec<String>,
}

impl Default for MatchmakingTimeControls {
    fn default() -> Self {
        Self {
            bullet: default_mm_bullet(),
            blitz: default_mm_blitz(),
            rapid: default_mm_rapid(),
            classical: default_mm_classical(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PuzzleConfig {
    #[serde(default = "default_puzzle_movetime")]
    pub movetime_ms: u64,
    #[serde(default = "default_puzzle_angle")]
    pub angle: String,
    #[serde(default = "default_puzzle_difficulty")]
    pub difficulty: String,
    #[serde(default = "default_puzzle_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_true")]
    pub rated: bool,
    #[serde(default = "default_puzzle_delay")]
    pub delay_ms: u64,
}

impl Default for PuzzleConfig {
    fn default() -> Self {
        Self {
            movetime_ms: default_puzzle_movetime(),
            angle: default_puzzle_angle(),
            difficulty: default_puzzle_difficulty(),
            batch_size: default_puzzle_batch_size(),
            rated: true,
            delay_ms: default_puzzle_delay(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub matchmaking_mode: Option<bool>,
    pub human_only: bool,
}

struct ConfigState {
    cfg: Arc<BotConfig>,
    mtime: Option<SystemTime>,
    last_checked: Instant,
}

/// Thread-safe config store with throttled mtime-based hot-reloading and zero-clone `Arc` reads.
#[derive(Clone)]
pub struct SharedConfig {
    path: PathBuf,
    overrides: CliOverrides,
    inner: Arc<RwLock<ConfigState>>,
}

impl SharedConfig {
    pub fn load(path: impl AsRef<Path>, overrides: CliOverrides) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let (cfg, mtime) = read_and_apply(&path, &overrides)?;
        Ok(Self {
            path,
            overrides,
            inner: Arc::new(RwLock::new(ConfigState {
                cfg: Arc::new(cfg),
                mtime,
                last_checked: Instant::now(),
            })),
        })
    }

    /// Returns the latest config as an `Arc` (zero struct clones, throttled filesystem check).
    pub fn get(&self) -> Arc<BotConfig> {
        {
            let guard = self.inner.read().expect("config lock poisoned");
            if guard.last_checked.elapsed() < CONFIG_RELOAD_INTERVAL {
                return Arc::clone(&guard.cfg);
            }
        }
        let disk_mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let mut guard = self.inner.write().expect("config lock poisoned");
        guard.last_checked = Instant::now();
        if disk_mtime == guard.mtime {
            return Arc::clone(&guard.cfg);
        }
        match read_and_apply(&self.path, &self.overrides) {
            Ok((new_cfg, new_mtime)) => {
                info!("Reloaded config from {}", self.path.display());
                guard.cfg = Arc::new(new_cfg);
                guard.mtime = new_mtime;
                Arc::clone(&guard.cfg)
            }
            Err(e) => {
                warn!("Failed to hot-reload config (keeping previous): {e:#}");
                Arc::clone(&guard.cfg)
            }
        }
    }

    pub fn is_human_only(&self) -> bool {
        self.overrides.human_only
    }
}

fn read_and_apply(path: &Path, overrides: &CliOverrides) -> Result<(BotConfig, Option<SystemTime>)> {
    let mtime = fs::metadata(path).and_then(|m| m.modified()).ok();
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    let mut cfg: BotConfig = serde_yaml::from_str(&raw)
        .with_context(|| format!("Failed to parse YAML config: {}", path.display()))?;

    if !cfg.url.ends_with('/') {
        cfg.url.push('/');
    }
    if let Some(allow_mm) = overrides.matchmaking_mode {
        cfg.games.auto_matchmaking = allow_mm;
    }
    if overrides.human_only {
        cfg.games.auto_matchmaking = false;
        cfg.games.accept_bot = false;
        cfg.games.accept_human = true;
        cfg.games.human_elo_range = None;
        cfg.games.human_must_be_rated = false;
    }
    Ok((cfg, mtime))
}

pub fn yaml_value_to_string(v: &serde_yaml::Value) -> String {
    match v {
        serde_yaml::Value::String(s) => s.clone(),
        serde_yaml::Value::Bool(b) => b.to_string(),
        serde_yaml::Value::Number(n) => n.to_string(),
        other => format!("{other:?}"),
    }
}

fn default_url() -> String { "https://lichess.org/".into() }
fn default_engine_path() -> String {
    "C:/Users/evanh/works/software/cutechess/engines/KittyEngineV5/KittyEngineV5.exe".into()
}
fn default_move_overhead() -> u64 { 140 }
fn default_concurrency() -> usize { 2 }
fn default_reserved_humans() -> usize { 1 }
fn default_max_per_user() -> usize { 5 }
fn default_min_increment() -> u64 { 1 }
fn default_max_increment() -> u64 { 20 }
fn default_max_base() -> u64 { 2700 }
fn default_bot_elo_range() -> Option<i32> { Some(100) }
fn default_true() -> bool { true }
fn default_rating_preference() -> String { "same".into() }
fn default_bullet_weight() -> u32 { 40 }
fn default_blitz_weight() -> u32 { 40 }
fn default_rapid_weight() -> u32 { 15 }
fn default_classical_weight() -> u32 { 5 }
fn default_mm_bullet() -> Vec<String> { vec!["1+1".into(), "2+1".into()] }
fn default_mm_blitz() -> Vec<String> {
    vec!["3+1".into(), "3+2".into(), "5+2".into(), "5+3".into()]
}
fn default_mm_rapid() -> Vec<String> {
    vec!["10+5".into(), "10+10".into(), "15+10".into()]
}
fn default_mm_classical() -> Vec<String> {
    vec!["15+15".into(), "20+10".into(), "20+15".into()]
}
fn default_variants() -> Vec<String> { vec!["standard".into()] }
fn default_time_controls() -> Vec<String> {
    vec!["bullet".into(), "blitz".into(), "rapid".into(), "classical".into()]
}
fn default_puzzle_movetime() -> u64 { 1000 }
fn default_puzzle_angle() -> String { "mix".into() }
fn default_puzzle_difficulty() -> String { "normal".into() }
fn default_puzzle_batch_size() -> usize { 1 }
fn default_puzzle_delay() -> u64 { 1000 }
