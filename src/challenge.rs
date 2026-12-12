use crate::config::GamesConfig;
use crate::models::Challenge;

/// Evaluates whether an incoming challenge should be accepted.
/// Returns `Ok(())` to accept, or `Err(decline_reason)` using Lichess decline reason keys.
pub fn evaluate_challenge(
    challenge: &Challenge,
    cfg: &GamesConfig,
    my_username: &str,
    human_only_mode: bool,
    active_games_with_user: usize,
) -> Result<(), &'static str> {
    let challenger_name = challenge.challenger_name();

    // Ignore challenges we created ourselves
    if challenger_name.eq_ignore_ascii_case(my_username) {
        return Ok(());
    }

    let is_bot = challenge.challenger_is_bot();

    // Opponent type checks
    if is_bot && (human_only_mode || !cfg.accept_bot) {
        return Err("noBot");
    }
    if !is_bot && !cfg.accept_human {
        return Err("onlyBot");
    }

    // Variant check
    if !cfg
        .variants
        .iter()
        .any(|v| v.eq_ignore_ascii_case(&challenge.variant.key))
    {
        return Err("variant");
    }

    // Time control & increment check
    if !cfg
        .time_controls
        .iter()
        .any(|tc| tc.eq_ignore_ascii_case(&challenge.speed))
    {
        return Err("timeControl");
    }
    if challenge.time_control.kind != "clock" {
        return Err("timeControl");
    }
    let Some(base) = challenge.time_control.limit else {
        return Err("timeControl");
    };
    let Some(inc) = challenge.time_control.increment else {
        return Err("timeControl");
    };
    if inc < cfg.min_increment || inc > cfg.max_increment || base < cfg.min_base || base > cfg.max_base {
        return Err("timeControl");
    }

    // Rated vs casual check
    if is_bot && cfg.bot_must_be_rated && !challenge.rated {
        return Err("rated");
    }
    if !is_bot && cfg.human_must_be_rated && !challenge.rated {
        return Err("rated");
    }

    // Block / allow lists
    if cfg
        .block_list
        .iter()
        .any(|u| u.eq_ignore_ascii_case(challenger_name))
    {
        return Err("generic");
    }
    if !cfg.allow_list.is_empty()
        && !cfg
            .allow_list
            .iter()
            .any(|u| u.eq_ignore_ascii_case(challenger_name))
    {
        return Err("generic");
    }

    // Simultaneous games per user limit
    if active_games_with_user >= cfg.max_per_user {
        return Err("later");
    }

    // ELO range check (`None` = no limit)
    let elo_range = if is_bot {
        cfg.bot_elo_range
    } else if human_only_mode {
        None
    } else {
        cfg.human_elo_range
    };

    if let (Some(diff), Some(c_r), Some(m_r)) = (
        elo_range,
        challenge.challenger_rating(),
        challenge.dest_user_rating(),
    ) {
        if (c_r - m_r).abs() > diff {
            return Err("generic");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ChallengePlayer, StreamEvent, TimeControl, VariantInfo};

    fn make_chal(is_bot: bool, rated: bool, rating: i32, inc: u64) -> Challenge {
        Challenge {
            id: "c1".into(),
            rated,
            variant: VariantInfo { key: "standard".into() },
            speed: "blitz".into(),
            time_control: TimeControl {
                kind: "clock".into(),
                limit: Some(180),
                increment: Some(inc),
            },
            challenger: Some(ChallengePlayer {
                name: Some("opp".into()),
                title: if is_bot { Some("BOT".into()) } else { None },
                rating: Some(rating),
            }),
            dest_user: Some(ChallengePlayer {
                name: Some("KittyEngineV5".into()),
                title: Some("BOT".into()),
                rating: Some(2400),
            }),
            decline_reason: None,
            decline_reason_key: None,
        }
    }

    #[test]
    fn bot_must_be_rated_and_within_elo() {
        let cfg = GamesConfig::default();
        assert_eq!(evaluate_challenge(&make_chal(true, false, 2400, 2), &cfg, "KittyEngineV5", false, 0), Err("rated"));
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2500, 2), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2300, 2), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2501, 2), &cfg, "KittyEngineV5", false, 0), Err("generic"));
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2299, 2), &cfg, "KittyEngineV5", false, 0), Err("generic"));
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2400, 0), &cfg, "KittyEngineV5", false, 0), Err("timeControl"));
    }

    #[test]
    fn human_accepted_regardless_of_elo_or_rated() {
        let cfg = GamesConfig::default();
        assert_eq!(evaluate_challenge(&make_chal(false, true, 600, 1), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(false, false, 600, 1), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(false, true, 3200, 1), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(false, false, 3200, 1), &cfg, "KittyEngineV5", false, 0), Ok(()));
        assert_eq!(evaluate_challenge(&make_chal(false, true, 2400, 0), &cfg, "KittyEngineV5", false, 0), Err("timeControl"));
    }

    #[test]
    fn human_only_mode_rejects_all_bots() {
        let cfg = GamesConfig::default();
        assert_eq!(evaluate_challenge(&make_chal(true, true, 2400, 2), &cfg, "KittyEngineV5", true, 0), Err("noBot"));
        assert_eq!(evaluate_challenge(&make_chal(false, false, 900, 2), &cfg, "KittyEngineV5", true, 0), Ok(()));
    }

    #[test]
    fn anonymous_null_challenger_parses_and_is_accepted() {
        let raw = r#"{
            "type": "challenge",
            "challenge": {
                "id": "anon123",
                "rated": false,
                "variant": {"key": "standard"},
                "speed": "blitz",
                "timeControl": {"type": "clock", "limit": 180, "increment": 2},
                "challenger": null,
                "destUser": {"name": "KittyEngineV5", "title": "BOT", "rating": 2745}
            }
        }"#;
        let ev: StreamEvent = serde_json::from_str(raw).expect("anonymous challenge must parse");
        let StreamEvent::Challenge { challenge } = ev else {
            panic!("expected Challenge event");
        };
        assert_eq!(challenge.challenger_name(), "Anonymous");
        assert!(!challenge.challenger_is_bot());

        let cfg = GamesConfig::default();
        assert_eq!(evaluate_challenge(&challenge, &cfg, "KittyEngineV5", true, 0), Ok(()));
        assert_eq!(evaluate_challenge(&challenge, &cfg, "KittyEngineV5", false, 0), Ok(()));
    }

    #[test]
    fn game_start_with_both_id_and_game_id_parses() {
        let raw = r#"{
            "type": "gameStart",
            "game": {
                "fullId": "4Lpc5OViABCD",
                "gameId": "4Lpc5OVi",
                "id": "4Lpc5OVi",
                "opponent": {"id": null, "username": "Anonymous"}
            }
        }"#;
        let ev: StreamEvent = serde_json::from_str(raw).expect("gameStart must parse");
        let StreamEvent::GameStart { game } = ev else {
            panic!("expected GameStart event");
        };
        assert_eq!(game.resolved_id(), Some("4Lpc5OVi"));
    }
}
