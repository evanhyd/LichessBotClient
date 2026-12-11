use crate::api::{ApiError, LichessClient};
use crate::config::{BotConfig, SpeedDistribution};
use crate::models::{OnlineBot, UserProfile};
use rand::Rng;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const CHALLENGE_EXPIRE_SECS: u64 = 30;
const DECLINE_COOLDOWN_SECS: u64 = 60 * 60; // 1 hour

pub struct Matchmaker {
    pending_challenge_id: Option<String>,
    pending_since: Option<Instant>,
    last_attempt: Option<Instant>,
    rate_limit_until: Option<Instant>,
    declined_until: HashMap<String, Instant>,
}

impl Matchmaker {
    pub fn new() -> Self {
        Self {
            pending_challenge_id: None,
            pending_since: None,
            last_attempt: None,
            rate_limit_until: None,
            declined_until: HashMap::new(),
        }
    }

    pub fn on_challenge_accepted(&mut self, game_id: &str) {
        if self.pending_challenge_id.as_deref() == Some(game_id) {
            self.pending_challenge_id = None;
            self.pending_since = None;
        }
    }

    pub fn on_challenge_declined(&mut self, challenge_id: &str, opponent: &str) {
        if self.pending_challenge_id.as_deref() == Some(challenge_id) {
            self.pending_challenge_id = None;
            self.pending_since = None;
        }
        self.declined_until.insert(
            opponent.to_lowercase(),
            Instant::now() + Duration::from_secs(DECLINE_COOLDOWN_SECS),
        );
    }

    pub fn on_game_finished(&mut self) {
        self.last_attempt = Some(Instant::now());
    }

    /// Periodic tick: cancels expired outgoing challenges and seeks a new bot opponent if eligible.
    pub async fn tick(
        &mut self,
        api: &LichessClient,
        cfg: &BotConfig,
        profile: &UserProfile,
        active_total: usize,
        active_bots: usize,
    ) {
        if !cfg.matchmaking.allow_matchmaking {
            return;
        }

        // Cancel expired pending challenge
        if let (Some(cid), Some(since)) = (&self.pending_challenge_id, self.pending_since) {
            if since.elapsed() >= Duration::from_secs(CHALLENGE_EXPIRE_SECS) {
                info!("Outgoing challenge {cid} expired after {CHALLENGE_EXPIRE_SECS}s, cancelling.");
                api.cancel_challenge(cid).await;
                self.pending_challenge_id = None;
                self.pending_since = None;
            } else {
                return;
            }
        }

        if let Some(until) = self.rate_limit_until {
            if Instant::now() < until {
                return;
            }
            self.rate_limit_until = None;
        }

        // Respect concurrency & reserved human slots
        let max_bot_games = cfg
            .challenge
            .concurrency
            .saturating_sub(cfg.challenge.games_reserved_for_humans);
        if active_total >= cfg.challenge.concurrency || active_bots >= max_bot_games {
            return;
        }
        if !cfg.matchmaking.allow_during_games && active_total > 0 {
            return;
        }

        let timeout = Duration::from_secs(cfg.matchmaking.challenge_timeout.max(1) * 60);
        if let Some(last) = self.last_attempt {
            if last.elapsed() < timeout {
                return;
            }
        }

        self.last_attempt = Some(Instant::now());
        let (base_secs, inc_secs) = choose_time_control(&cfg.matchmaking.speed_distribution);
        let category = game_category(&cfg.matchmaking.challenge_variant, base_secs, inc_secs);

        let (min_rating, max_rating) = rating_bounds(cfg, profile, category);
        info!(
            "Matchmaking: seeking {category} ({}+{}) bot in [{min_rating}, {max_rating}]...",
            base_secs / 60,
            inc_secs
        );

        let online_bots = match api.get_online_bots().await {
            Ok(bots) => bots,
            Err(e) => {
                warn!("Failed to fetch online bots: {e:#}");
                return;
            }
        };

        let now = Instant::now();
        self.declined_until.retain(|_, &mut exp| exp > now);

        let candidates: Vec<&OnlineBot> = online_bots
            .iter()
            .filter(|b| {
                !b.username.eq_ignore_ascii_case(&profile.username)
                    && !self.declined_until.contains_key(&b.username.to_lowercase())
                    && !cfg
                        .matchmaking
                        .block_list
                        .iter()
                        .any(|bl| bl.eq_ignore_ascii_case(&b.username))
                    && b.perfs.get(category).is_some_and(|p| {
                        p.games > 0 && p.rating >= min_rating && p.rating <= max_rating
                    })
            })
            .collect();

        if candidates.is_empty() {
            info!("No suitable online bots found for {category} in [{min_rating}, {max_rating}].");
            return;
        }

        let chosen = {
            let mut rng = rand::rng();
            candidates[rng.random_range(0..candidates.len())]
        };

        let rated = cfg.matchmaking.challenge_mode.eq_ignore_ascii_case("rated");
        info!(
            "Challenging bot {} ({}+{}, {})",
            chosen.username,
            base_secs / 60,
            inc_secs,
            if rated { "rated" } else { "casual" }
        );

        match api
            .create_challenge(
                &chosen.username,
                base_secs,
                inc_secs,
                &cfg.matchmaking.challenge_variant,
                rated,
            )
            .await
        {
            Ok(cid) => {
                info!("Created outgoing challenge {cid} against {}", chosen.username);
                self.pending_challenge_id = Some(cid);
                self.pending_since = Some(Instant::now());
            }
            Err(ApiError::RateLimited { retry_after }) => {
                warn!("Matchmaking rate-limited, cooling down {}s", retry_after.as_secs());
                self.rate_limit_until = Some(Instant::now() + retry_after);
            }
            Err(ApiError::Other(e)) => {
                warn!("Could not challenge {}: {e:#}", chosen.username);
                self.declined_until.insert(
                    chosen.username.to_lowercase(),
                    Instant::now() + Duration::from_secs(DECLINE_COOLDOWN_SECS),
                );
            }
        }
    }
}

pub fn choose_time_control(dist: &SpeedDistribution) -> (u64, u64) {
    let mut rng = rand::rng();
    let total = dist.bullet + dist.blitz + dist.rapid;
    let roll = if total == 0 {
        0
    } else {
        rng.random_range(0..total)
    };

    if roll < dist.bullet {
        // True Lichess bullet time controls (base + 40*inc < 180) with >= 1s increment
        const BULLET: &[(u64, u64)] = &[(60, 1), (60, 2), (120, 1)];
        BULLET[rng.random_range(0..BULLET.len())]
    } else if roll < dist.bullet + dist.blitz {
        const BLITZ: &[(u64, u64)] = &[(180, 1), (180, 2), (180, 3), (300, 1), (300, 2), (300, 3)];
        BLITZ[rng.random_range(0..BLITZ.len())]
    } else {
        const RAPID_BASE: &[u64] = &[600, 720, 900, 1200];
        const RAPID_INC: &[u64] = &[1, 5, 10, 15];
        (
            RAPID_BASE[rng.random_range(0..RAPID_BASE.len())],
            RAPID_INC[rng.random_range(0..RAPID_INC.len())],
        )
    }
}

pub fn game_category(variant: &str, base_secs: u64, inc_secs: u64) -> &'static str {
    if !variant.eq_ignore_ascii_case("standard") {
        return "standard";
    }
    let est = base_secs + 40 * inc_secs;
    if est < 180 {
        "bullet"
    } else if est < 480 {
        "blitz"
    } else if est < 1500 {
        "rapid"
    } else {
        "classical"
    }
}

fn rating_bounds(cfg: &BotConfig, profile: &UserProfile, category: &str) -> (i32, i32) {
    if let (Some(diff), Some(my_rating)) = (
        cfg.matchmaking.opponent_rating_difference,
        profile.rating_for(category),
    ) {
        return (my_rating - diff, my_rating + diff);
    }
    (cfg.matchmaking.opponent_min_rating, cfg.matchmaking.opponent_max_rating)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_controls_always_have_increment_and_match_weights() {
        let dist = SpeedDistribution { bullet: 40, blitz: 40, rapid: 20 };
        let (mut bullet, mut blitz, mut rapid) = (0usize, 0usize, 0usize);
        for _ in 0..10_000 {
            let (base, inc) = choose_time_control(&dist);
            assert!(inc >= 1, "increment must be >= 1s");
            match game_category("standard", base, inc) {
                "bullet" => bullet += 1,
                "blitz" => blitz += 1,
                _ => rapid += 1,
            }
        }
        assert!((3700..=4300).contains(&bullet), "bullet={bullet}");
        assert!((3700..=4300).contains(&blitz), "blitz={blitz}");
        assert!((1700..=2300).contains(&rapid), "rapid={rapid}");
    }
}
