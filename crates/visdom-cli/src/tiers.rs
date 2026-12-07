//! Which Claude Code model tier (sonnet, opus, haiku) a gateway alias serves,
//! and one alias per tier for a session.
//!
//! The gateway may declare the tier of an alias; where it does not, the alias
//! is read by its name (`claude-opus-5` is opus, `my-sonnet` is nothing).

use tracevault_cli::agent::Agent;

use crate::gateway::{self, OpenProject};

/// A Claude Code model tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Sonnet,
    Opus,
    Haiku,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Sonnet, Tier::Opus, Tier::Haiku];

    /// The tier's name, as the gateway declares it.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Sonnet => "sonnet",
            Tier::Opus => "opus",
            Tier::Haiku => "haiku",
        }
    }

    /// The Claude Code setting that names the tier's model.
    pub fn setting(self) -> &'static str {
        match self {
            Tier::Sonnet => "ANTHROPIC_DEFAULT_SONNET_MODEL",
            Tier::Opus => "ANTHROPIC_DEFAULT_OPUS_MODEL",
            Tier::Haiku => "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        }
    }

    /// The tier of an exact name, trimmed and case-insensitive.
    pub fn parse(name: &str) -> Option<Tier> {
        let name = name.trim();
        Tier::ALL
            .into_iter()
            .find(|tier| tier.name().eq_ignore_ascii_case(name))
    }

    /// The tier an alias names: after an optional `claude-`, the family name
    /// must open the alias and end it or be followed by a non-letter
    /// (`claude-opus-5`, `Haiku4`; not `my-sonnet`, `sonnets`, `opusplan`).
    pub fn named_in(alias: &str) -> Option<Tier> {
        let lower = alias.to_ascii_lowercase();
        let rest = lower.strip_prefix("claude-").unwrap_or(&lower);
        Tier::ALL.into_iter().find(|tier| {
            rest.strip_prefix(tier.name()).is_some_and(|after| {
                after
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphabetic())
            })
        })
    }
}

/// An alias with the tier the gateway declares for it, if it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub alias: String,
    pub declared: Option<Tier>,
}

impl Candidate {
    /// The declared tier, else the one the name says.
    fn tier(&self) -> Option<Tier> {
        self.declared.or_else(|| Tier::named_in(&self.alias))
    }
}

/// `aliases` in their order, each with the tier `project` declares for it.
pub fn candidates(project: &OpenProject, aliases: &[String]) -> Vec<Candidate> {
    aliases
        .iter()
        .map(|alias| Candidate {
            alias: alias.clone(),
            declared: project
                .models
                .iter()
                .flatten()
                .find(|m| &m.alias == alias)
                .and_then(|m| m.tier),
        })
        .collect()
}

/// Why a tier got its alias, for the summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The main model is of this tier.
    Main,
    /// The gateway declares the alias for the tier.
    Declared,
    /// The alias's name says the tier.
    Named,
    /// No candidate: the main model stands in.
    NoAlias,
}

/// The main model and one alias per tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierModels {
    pub main: String,
    sonnet: (String, Origin),
    opus: (String, Origin),
    haiku: (String, Origin),
}

impl TierModels {
    fn entry(&self, tier: Tier) -> &(String, Origin) {
        match tier {
            Tier::Sonnet => &self.sonnet,
            Tier::Opus => &self.opus,
            Tier::Haiku => &self.haiku,
        }
    }

    /// The alias the tier uses.
    pub fn get(&self, tier: Tier) -> &str {
        &self.entry(tier).0
    }

    /// Why the tier uses it.
    pub fn origin(&self, tier: Tier) -> Origin {
        self.entry(tier).1
    }
}

/// One alias per tier: the main model for its own tier, else the first
/// candidate declaring the tier, else the first undeclared one named for it,
/// else the main model.
pub fn tier_models(main: &str, candidates: &[Candidate]) -> TierModels {
    let main_tier = candidates
        .iter()
        .find(|c| c.alias == main)
        .map_or_else(|| Tier::named_in(main), Candidate::tier);
    let resolve = |tier: Tier| -> (String, Origin) {
        if main_tier == Some(tier) {
            return (main.to_string(), Origin::Main);
        }
        if let Some(c) = candidates.iter().find(|c| c.declared == Some(tier)) {
            return (c.alias.clone(), Origin::Declared);
        }
        if let Some(c) = candidates
            .iter()
            .find(|c| c.declared.is_none() && Tier::named_in(&c.alias) == Some(tier))
        {
            return (c.alias.clone(), Origin::Named);
        }
        (main.to_string(), Origin::NoAlias)
    };
    TierModels {
        main: main.to_string(),
        sonnet: resolve(Tier::Sonnet),
        opus: resolve(Tier::Opus),
        haiku: resolve(Tier::Haiku),
    }
}

/// Configured, else (Claude Code only) first sonnet-tier candidate, else first
/// opus-tier one, else `gateway::pick_model(agent, None, aliases)`.
pub fn pick_main(
    agent: Agent,
    configured: Option<&str>,
    candidates: &[Candidate],
) -> Option<String> {
    if let Some(model) = configured.map(str::trim).filter(|m| !m.is_empty()) {
        return Some(model.to_string());
    }
    if agent == Agent::ClaudeCode {
        for tier in [Tier::Sonnet, Tier::Opus] {
            if let Some(c) = candidates.iter().find(|c| c.tier() == Some(tier)) {
                return Some(c.alias.clone());
            }
        }
    }
    let aliases: Vec<String> = candidates.iter().map(|c| c.alias.clone()).collect();
    gateway::pick_model(agent, None, &aliases)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(alias: &str, declared: Option<Tier>) -> Candidate {
        Candidate {
            alias: alias.to_string(),
            declared,
        }
    }

    fn project(models: Option<Vec<(&str, Option<Tier>)>>) -> OpenProject {
        use crate::gateway::ProjectModel;
        OpenProject {
            id: "p-1".to_string(),
            slug: "alpha".to_string(),
            name: "Alpha".to_string(),
            models: models.map(|list| {
                list.into_iter()
                    .map(|(alias, tier)| ProjectModel {
                        alias: alias.to_string(),
                        subscription: true,
                        tier,
                    })
                    .collect()
            }),
        }
    }

    #[test]
    fn candidates_carry_the_tier_the_gateway_declares_in_the_order_asked() {
        let aliases: Vec<String> = ["fast", "claude-opus", "unlisted", "big"]
            .map(String::from)
            .to_vec();
        let declared = project(Some(vec![
            ("big", Some(Tier::Opus)),
            ("claude-opus", None),
            ("fast", Some(Tier::Haiku)),
        ]));
        assert_eq!(
            candidates(&declared, &aliases),
            vec![
                c("fast", Some(Tier::Haiku)),
                c("claude-opus", None),
                c("unlisted", None),
                c("big", Some(Tier::Opus)),
            ]
        );
        // A gateway that sends no list declares nothing.
        assert!(candidates(&project(None), &aliases)
            .iter()
            .all(|candidate| candidate.declared.is_none()));
    }

    #[test]
    fn the_main_model_takes_its_tier_by_name_or_by_declaration() {
        // Not among the candidates: its name says its tier.
        let t = tier_models("claude-opus", &[c("fast", Some(Tier::Haiku))]);
        assert_eq!(
            (t.get(Tier::Opus), t.origin(Tier::Opus)),
            ("claude-opus", Origin::Main)
        );
        assert_eq!(t.get(Tier::Haiku), "fast");
        // A declared tier wins over the name: `claude-opus` declared sonnet
        // is the sonnet, and the opus tier has no alias.
        let t = tier_models("claude-opus", &[c("claude-opus", Some(Tier::Sonnet))]);
        assert_eq!(
            (t.get(Tier::Sonnet), t.origin(Tier::Sonnet)),
            ("claude-opus", Origin::Main)
        );
        assert_eq!(t.origin(Tier::Opus), Origin::NoAlias);
    }

    #[test]
    fn a_tier_is_named_in_the_prefix_only() {
        for (alias, tier) in [
            ("sonnet-eu", Some(Tier::Sonnet)),
            ("claude-sonnet", Some(Tier::Sonnet)),
            ("claude-opus-5", Some(Tier::Opus)),
            ("Haiku4", Some(Tier::Haiku)),
            ("CLAUDE-OPUS", Some(Tier::Opus)),
            ("opus", Some(Tier::Opus)),
            ("my-sonnet", None),
            ("sonnets", None),
            ("opusplan", None),
            ("claude-", None),
            ("gpt-general", None),
            ("", None),
        ] {
            assert_eq!(Tier::named_in(alias), tier, "{alias}");
        }
    }

    #[test]
    fn each_tier_gets_its_alias_and_a_missing_one_the_main_model() {
        let t = tier_models(
            "claude-sonnet",
            &[c("claude-sonnet", None), c("claude-opus", None)],
        );
        assert_eq!(
            (t.get(Tier::Sonnet), t.origin(Tier::Sonnet)),
            ("claude-sonnet", Origin::Main)
        );
        assert_eq!(
            (t.get(Tier::Opus), t.origin(Tier::Opus)),
            ("claude-opus", Origin::Named)
        );
        assert_eq!(
            (t.get(Tier::Haiku), t.origin(Tier::Haiku)),
            ("claude-sonnet", Origin::NoAlias)
        );
    }

    #[test]
    fn a_declared_tier_wins_over_a_name_and_the_first_wins_among_equals() {
        let list = [
            c("claude-opus", None),
            c("coding-main", Some(Tier::Opus)),
            c("coding-alt", Some(Tier::Opus)),
            c("claude-opus-eu", None),
        ];
        let t = tier_models("x", &list);
        assert_eq!(
            (t.get(Tier::Opus), t.origin(Tier::Opus)),
            ("coding-main", Origin::Declared)
        );
        // A declaration also overrules the name: this alias is not sonnet.
        let t = tier_models("x", &[c("claude-sonnet", Some(Tier::Haiku))]);
        assert_eq!(t.get(Tier::Haiku), "claude-sonnet");
        assert_eq!(t.origin(Tier::Sonnet), Origin::NoAlias);
    }

    #[test]
    fn the_main_model_is_the_alias_of_its_own_tier() {
        let t = tier_models(
            "claude-opus-eu",
            &[c("claude-opus", None), c("claude-opus-eu", None)],
        );
        assert_eq!(
            (t.get(Tier::Opus), t.origin(Tier::Opus)),
            ("claude-opus-eu", Origin::Main)
        );
    }

    #[test]
    fn a_main_model_of_no_tier_stands_in_for_all() {
        let t = tier_models("local-assistant", &[c("local-assistant", None)]);
        for tier in Tier::ALL {
            assert_eq!(
                (t.get(tier), t.origin(tier)),
                ("local-assistant", Origin::NoAlias)
            );
        }
    }

    #[test]
    fn the_main_model_is_configured_else_sonnet_else_opus_else_named_for_the_agent() {
        let list = [
            c("claude-haiku", None),
            c("claude-opus", None),
            c("fast", Some(Tier::Sonnet)),
        ];
        assert_eq!(
            pick_main(Agent::ClaudeCode, Some(" mine "), &list).as_deref(),
            Some("mine")
        );
        assert_eq!(
            pick_main(Agent::ClaudeCode, None, &list).as_deref(),
            Some("fast")
        );
        assert_eq!(
            pick_main(Agent::ClaudeCode, None, &list[..2]).as_deref(),
            Some("claude-opus")
        );
        assert_eq!(
            pick_main(Agent::ClaudeCode, None, &list[..1]).as_deref(),
            Some("claude-haiku")
        );
        assert_eq!(
            pick_main(Agent::ClaudeCode, None, &[c("local-coder", None)]),
            None
        );
        // Codex is as before: no tiers.
        assert_eq!(
            pick_main(
                Agent::Codex,
                None,
                &[c("claude-sonnet", None), c("gpt-general", None)]
            )
            .as_deref(),
            Some("gpt-general")
        );
    }
}
