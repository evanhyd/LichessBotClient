use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashMap;

/// Deserializes `null` or missing values as `T::default()` instead of failing.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn null_as_startpos<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.filter(|s| !s.is_empty()).unwrap_or_else(default_startpos))
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserProfile {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub perfs: HashMap<String, Perf>,
}

impl UserProfile {
    pub fn is_bot(&self) -> bool {
        self.title.as_deref() == Some("BOT")
    }

    pub fn rating_for(&self, category: &str) -> Option<i32> {
        let perf = self.perfs.get(category);
        if let Some(p) = perf {
            if p.games > 0 {
                return Some(p.rating);
            }
        }
        // Fallback if provisional / 0 games in this category (e.g., classical)
        for fallback in ["rapid", "blitz", "bullet"] {
            if let Some(p) = self.perfs.get(fallback) {
                if p.games > 0 {
                    return Some(p.rating);
                }
            }
        }
        perf.map(|p| p.rating)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Perf {
    #[serde(default, deserialize_with = "null_as_default")]
    pub games: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rating: i32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OnlineBot {
    pub username: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub perfs: HashMap<String, Perf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserStatus {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub playing: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenTestEntry {
    #[serde(default, deserialize_with = "null_as_default")]
    pub scopes: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum StreamEvent {
    #[serde(rename = "challenge")]
    Challenge { challenge: Challenge },
    #[serde(rename = "challengeCanceled")]
    ChallengeCanceled { challenge: Challenge },
    #[serde(rename = "challengeDeclined")]
    ChallengeDeclined { challenge: Challenge },
    #[serde(rename = "gameStart")]
    GameStart { game: GameStartInfo },
    #[serde(rename = "gameFinish")]
    GameFinish { game: GameStartInfo },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GameStartInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, rename = "gameId")]
    pub game_id: Option<String>,
    #[serde(default)]
    pub opponent: Option<OpponentInfo>,
}

impl GameStartInfo {
    pub fn resolved_id(&self) -> Option<&str> {
        self.id
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.game_id.as_deref().filter(|s| !s.is_empty()))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpponentInfo {
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NowPlayingResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    pub now_playing: Vec<GameStartInfo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Challenge {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rated: bool,
    pub variant: VariantInfo,
    #[serde(default, deserialize_with = "null_as_default")]
    pub speed: String,
    pub time_control: TimeControl,
    #[serde(default)]
    pub challenger: Option<ChallengePlayer>,
    #[serde(default)]
    pub dest_user: Option<ChallengePlayer>,
    #[serde(default)]
    pub decline_reason: Option<String>,
    #[serde(default)]
    pub decline_reason_key: Option<String>,
}

impl Challenge {
    pub fn challenger_name(&self) -> &str {
        self.challenger
            .as_ref()
            .and_then(|p| p.name.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or("Anonymous")
    }

    pub fn challenger_is_bot(&self) -> bool {
        self.challenger.as_ref().is_some_and(|p| p.is_bot())
    }

    pub fn challenger_rating(&self) -> Option<i32> {
        self.challenger.as_ref().and_then(|p| p.rating)
    }

    pub fn dest_user_name(&self) -> &str {
        self.dest_user
            .as_ref()
            .and_then(|p| p.name.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
    }

    pub fn dest_user_rating(&self) -> Option<i32> {
        self.dest_user.as_ref().and_then(|p| p.rating)
    }

    pub fn time_control_key(&self) -> Option<String> {
        match (self.time_control.limit, self.time_control.increment) {
            (Some(base), Some(inc)) => Some(format!("{base}+{inc}")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VariantInfo {
    #[serde(default, deserialize_with = "null_as_default")]
    pub key: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeControl {
    #[serde(rename = "type", default, deserialize_with = "null_as_default")]
    pub kind: String,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub increment: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChallengePlayer {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub rating: Option<i32>,
}

impl ChallengePlayer {
    pub fn is_bot(&self) -> bool {
        self.title.as_deref() == Some("BOT")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type")]
pub enum GameEvent {
    #[serde(rename = "gameFull")]
    GameFull(Box<GameFull>),
    #[serde(rename = "gameState")]
    GameState(GameState),
    #[serde(rename = "chatLine")]
    ChatLine {
        #[serde(default, deserialize_with = "null_as_default")]
        username: String,
        #[serde(default, deserialize_with = "null_as_default")]
        text: String,
        #[serde(default, deserialize_with = "null_as_default")]
        room: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameClock {
    #[serde(default, deserialize_with = "null_as_default")]
    pub initial: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub increment: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameFull {
    #[serde(default, deserialize_with = "null_as_default")]
    pub speed: String,
    #[serde(default)]
    pub clock: Option<GameClock>,
    #[serde(default = "default_startpos", deserialize_with = "null_as_startpos")]
    pub initial_fen: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub white: GamePlayer,
    #[serde(default, deserialize_with = "null_as_default")]
    pub black: GamePlayer,
    pub state: GameState,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GamePlayer {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub rating: Option<i32>,
}

impl GamePlayer {
    pub fn is_bot(&self) -> bool {
        self.title.as_deref() == Some("BOT")
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GameState {
    #[serde(default, deserialize_with = "null_as_default")]
    pub moves: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub wtime: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub btime: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub winc: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub binc: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    pub status: String,
    #[serde(default)]
    pub winner: Option<String>,
}

impl GameState {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "started" | "created")
    }

    pub fn ply(&self) -> usize {
        self.moves.split_whitespace().count()
    }
}

fn default_startpos() -> String {
    "startpos".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct PuzzleBatchResponse {
    #[serde(default, deserialize_with = "null_as_default")]
    pub puzzles: Vec<PuzzleEntry>,
    #[serde(default)]
    pub glicko: Option<PuzzleGlicko>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PuzzleEntry {
    pub game: PuzzleGame,
    pub puzzle: PuzzleInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PuzzleGame {
    #[serde(default, deserialize_with = "null_as_default")]
    pub pgn: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PuzzleInfo {
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rating: i32,
    #[serde(default, deserialize_with = "null_as_default")]
    pub solution: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub themes: Vec<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub initial_ply: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PuzzleGlicko {
    pub rating: f64,
    #[serde(default)]
    pub deviation: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PuzzleSolutionSubmit {
    pub id: String,
    pub win: bool,
    pub rated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PuzzleBatchSubmitRequest {
    pub solutions: Vec<PuzzleSolutionSubmit>,
}
