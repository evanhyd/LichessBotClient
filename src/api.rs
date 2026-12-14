use crate::models::{
    GameStartInfo, NowPlayingResponse, OnlineBot, PuzzleBatchResponse, PuzzleBatchSubmitRequest,
    PuzzleSolutionSubmit, TokenTestEntry, UserProfile, UserStatus,
};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::warn;

pub(crate) const MAX_CHAT_LEN: usize = 140;

#[derive(Debug, Clone)]
pub struct LichessClient {
    client: Client,
    base_url: String,
    token: String,
}

#[derive(Debug)]
pub enum ApiError {
    RateLimited { retry_after: Duration },
    Other(anyhow::Error),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::RateLimited { retry_after } => {
                write!(f, "Rate limited (429), retry after {}s", retry_after.as_secs())
            }
            ApiError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl LichessClient {
    pub fn new(token: &str, base_url: &str) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}"))
                .context("Invalid token for Authorization header")?,
        );
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static("LichessBotClient/0.1.0"),
        );

        let client = Client::builder()
            .default_headers(headers)
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .context("Failed to build HTTP client")?;

        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.to_string(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    pub async fn verify_token(&self) -> Result<()> {
        let resp = self
            .client
            .post(self.url("/api/token/test"))
            .body(self.token.clone())
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("Failed to reach /api/token/test")?;

        if !resp.status().is_success() {
            bail!("Token verification failed with HTTP {}", resp.status());
        }

        let map: HashMap<String, Option<TokenTestEntry>> = resp
            .json()
            .await
            .context("Failed to parse /api/token/test response")?;

        let entry = map
            .get(&self.token)
            .and_then(|o| o.as_ref())
            .ok_or_else(|| anyhow!("Token is invalid or expired — check config.yml"))?;

        let has_bot_play = entry.scopes.split(',').any(|s| s.trim() == "bot:play");
        if !has_bot_play {
            bail!(
                "Token is missing required 'bot:play' scope (current scopes: {})",
                entry.scopes
            );
        }
        Ok(())
    }

    pub async fn get_profile(&self) -> Result<UserProfile> {
        let resp = self
            .client
            .get(self.url("/api/account"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("Failed to fetch /api/account")?;

        if !resp.status().is_success() {
            bail!("GET /api/account failed with HTTP {}", resp.status());
        }
        resp.json().await.context("Failed to parse UserProfile")
    }

    /// Fetches all games currently in progress for this account (`GET /api/account/playing`).
    pub async fn get_playing_games(&self) -> Result<Vec<GameStartInfo>> {
        let resp = self
            .client
            .get(self.url("/api/account/playing"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("Failed to fetch /api/account/playing")?;

        if !resp.status().is_success() {
            bail!("GET /api/account/playing failed with HTTP {}", resp.status());
        }
        let parsed: NowPlayingResponse = resp
            .json()
            .await
            .context("Failed to parse /api/account/playing response")?;
        Ok(parsed.now_playing)
    }

    pub async fn open_event_stream(&self) -> std::result::Result<Response, ApiError> {
        let resp = self
            .client
            .get(self.url("/api/stream/event"))
            .send()
            .await
            .map_err(|e| ApiError::Other(e.into()))?;

        check_api_response(resp, "Event stream").await
    }

    pub async fn open_game_stream(&self, game_id: &str) -> std::result::Result<Response, ApiError> {
        let resp = self
            .client
            .get(self.url(&format!("/api/bot/game/stream/{game_id}")))
            .send()
            .await
            .map_err(|e| ApiError::Other(e.into()))?;

        check_api_response(resp, &format!("Game stream {game_id}")).await
    }

    pub async fn accept_challenge(&self, challenge_id: &str) -> Result<()> {
        let resp = self
            .client
            .post(self.url(&format!("/api/challenge/{challenge_id}/accept")))
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Accept challenge {challenge_id} failed ({status}): {text}");
        }
        Ok(())
    }

    pub async fn decline_challenge(&self, challenge_id: &str, reason: &str) -> Result<()> {
        let resp = self
            .client
            .post(self.url(&format!("/api/challenge/{challenge_id}/decline")))
            .form(&[("reason", reason)])
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        if !resp.status().is_success() {
            warn!(
                "Decline challenge {challenge_id} returned HTTP {}",
                resp.status()
            );
        }
        Ok(())
    }

    pub async fn cancel_challenge(&self, challenge_id: &str) {
        let _ = self
            .client
            .post(self.url(&format!("/api/challenge/{challenge_id}/cancel")))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
    }

    pub async fn create_challenge(
        &self,
        username: &str,
        base_secs: u64,
        inc_secs: u64,
        variant: &str,
        rated: bool,
    ) -> std::result::Result<String, ApiError> {
        let params = [
            ("rated", if rated { "true" } else { "false" }.to_string()),
            ("clock.limit", base_secs.to_string()),
            ("clock.increment", inc_secs.to_string()),
            ("variant", variant.to_string()),
        ];

        let resp = self
            .client
            .post(self.url(&format!("/api/challenge/{username}")))
            .form(&params)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| ApiError::Other(e.into()))?;

        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_rate_limit_delay(resp).await;
            return Err(ApiError::RateLimited { retry_after });
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            // HTTP 400 + bot.vsBot.day means the OPPONENT hit their daily limit — only skip them, not our matchmaker
            if status == StatusCode::BAD_REQUEST && body.contains("bot.vsBot.day") {
                return Err(ApiError::Other(anyhow!(
                    "Opponent {username} reached their daily bot-vs-bot game limit (bot.vsBot.day)"
                )));
            }
            return Err(ApiError::Other(anyhow!(
                "Challenge {username} failed ({status}): {body}"
            )));
        }

        let val: serde_json::Value = resp.json().await.map_err(|e| ApiError::Other(e.into()))?;
        let id = val
            .get("challenge")
            .and_then(|c| c.get("id"))
            .or_else(|| val.get("id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::Other(anyhow!("Missing challenge id in response: {val}")))?;

        Ok(id.to_string())
    }

    pub async fn get_online_bots(&self) -> Result<Vec<OnlineBot>> {
        let resp = self
            .client
            .get(self.url("/api/bot/online?nb=1000"))
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .context("Failed to fetch /api/bot/online")?;

        if !resp.status().is_success() {
            bail!("GET /api/bot/online failed with HTTP {}", resp.status());
        }

        let body = resp.text().await?;
        let mut bots = Vec::new();
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(bot) = serde_json::from_str::<OnlineBot>(trimmed) {
                bots.push(bot);
            }
        }
        Ok(bots)
    }

    /// Batch-checks which of the given users are currently playing a game via `GET /api/users/status`.
    /// Returns a lowercase set of usernames/ids that have `playing == true`.
    pub async fn get_playing_users(&self, usernames: &[&str]) -> Result<HashSet<String>> {
        let mut playing = HashSet::new();
        for chunk in usernames.chunks(100) {
            let ids = chunk.join(",");
            let url = self.url(&format!("/api/users/status?ids={ids}"));
            let resp = self
                .client
                .get(&url)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .context("Failed to fetch /api/users/status")?;

            if !resp.status().is_success() {
                bail!("GET /api/users/status failed with HTTP {}", resp.status());
            }

            let statuses: Vec<UserStatus> = resp.json().await?;
            for st in statuses {
                if st.playing {
                    if !st.id.is_empty() {
                        playing.insert(st.id.to_lowercase());
                    }
                    if !st.name.is_empty() {
                        playing.insert(st.name.to_lowercase());
                    }
                }
            }
        }
        Ok(playing)
    }

    pub async fn make_move(&self, game_id: &str, uci_move: &str) -> Result<()> {
        let url = self.url(&format!("/api/bot/game/{game_id}/move/{uci_move}"));
        let mut last_err = None;
        for attempt in 0..3 {
            match self.client.post(&url).timeout(Duration::from_secs(5)).send().await {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp) if resp.status() == StatusCode::BAD_REQUEST => {
                    let body = resp.text().await.unwrap_or_default();
                    bail!("Move {uci_move} rejected by Lichess (400): {body}");
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    last_err = Some(anyhow!("HTTP {status}: {body}"));
                }
                Err(e) => {
                    last_err = Some(e.into());
                }
            }
            tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Failed to send move {uci_move}")))
    }

    pub async fn send_chat(&self, game_id: &str, room: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if text.chars().count() > MAX_CHAT_LEN {
            warn!("Chat message too long ({} chars), skipping", text.chars().count());
            return;
        }
        let res = self
            .client
            .post(self.url(&format!("/api/bot/game/{game_id}/chat")))
            .form(&[("room", room), ("text", text)])
            .timeout(Duration::from_secs(5))
            .send()
            .await;

        if let Err(e) = res {
            warn!("Failed to send chat to {room} in {game_id}: {e}");
        }
    }

    pub async fn get_puzzle_batch(
        &self,
        angle: &str,
        nb: usize,
        difficulty: &str,
    ) -> std::result::Result<PuzzleBatchResponse, ApiError> {
        let nb_clamped = nb.clamp(1, 50);
        let url = self.url(&format!(
            "/api/puzzle/batch/{angle}?nb={nb_clamped}&difficulty={difficulty}"
        ));
        let resp = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| ApiError::Other(e.into()))?;

        let resp = check_api_response(resp, &format!("GET {url}")).await?;
        resp.json()
            .await
            .map_err(|e| ApiError::Other(e.into()))
    }

    pub async fn submit_puzzle_batch(
        &self,
        angle: &str,
        nb: usize,
        difficulty: &str,
        solutions: Vec<PuzzleSolutionSubmit>,
    ) -> std::result::Result<PuzzleBatchResponse, ApiError> {
        let nb_clamped = nb.clamp(1, 50);
        let url = self.url(&format!(
            "/api/puzzle/batch/{angle}?nb={nb_clamped}&difficulty={difficulty}"
        ));
        let payload = PuzzleBatchSubmitRequest { solutions };
        let resp = self
            .client
            .post(&url)
            .json(&payload)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| ApiError::Other(e.into()))?;

        let resp = check_api_response(resp, &format!("POST {url}")).await?;
        resp.json()
            .await
            .map_err(|e| ApiError::Other(e.into()))
    }
}

async fn parse_rate_limit_delay(resp: Response) -> Duration {
    let body = resp.text().await.unwrap_or_default();
    let retry_secs = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("ratelimit")?.get("seconds")?.as_u64())
        .unwrap_or(60)
        .max(60);
    Duration::from_secs(retry_secs)
}

async fn check_api_response(resp: Response, ctx: &str) -> std::result::Result<Response, ApiError> {
    if resp.status() == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = parse_rate_limit_delay(resp).await;
        return Err(ApiError::RateLimited { retry_after });
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::Other(anyhow!("{ctx} failed ({status}): {body}")));
    }
    Ok(resp)
}

/// Spawns a task that reads an NDJSON streaming HTTP response line-by-line
/// and forwards each line (including empty keepalive lines) into an mpsc channel.
pub fn spawn_ndjson_reader(resp: Response) -> mpsc::Receiver<Result<String>> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::<u8>::with_capacity(4096);

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    buf.extend_from_slice(&bytes);
                    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        let line = match std::str::from_utf8(&buf[..pos]) {
                            Ok(s) => s.trim().to_string(),
                            Err(_) => String::from_utf8_lossy(&buf[..pos]).trim().to_string(),
                        };
                        buf.drain(..=pos);
                        if tx.send(Ok(line)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(anyhow!("Stream read error: {e}"))).await;
                    return;
                }
            }
        }
        if !buf.is_empty() {
            let tail = String::from_utf8_lossy(&buf).trim().to_string();
            if !tail.is_empty() {
                let _ = tx.send(Ok(tail)).await;
            }
        }
    });
    rx
}
