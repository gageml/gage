//! Builder for the Pi session that runs a Gage skill, shared by
//! `gage resolve` and the scan view's resolve action.

use std::path::Path;
use std::process::Command;

use gage_session::{ModelSizes, SkillSession};

use crate::plugin::target;

/// The `pi` command that runs `session`. The prompt is the skill's
/// command and its arguments, and the session is named. A model that
/// is a size resolves under `sizes`; no model passes none, so Pi uses
/// its own. The extra arguments pass to `pi` verbatim, ahead of the
/// prompt.
pub(crate) fn skill_command(pi: &Path, session: &SkillSession<'_>, sizes: &ModelSizes) -> Command {
    let mut cmd = Command::new(pi);
    cmd.arg("--name").arg(session.name);
    if let Some(model) = session.model {
        cmd.arg("--model").arg(sizes.get(model).unwrap_or(model));
    }
    cmd.args(session.extra_args);
    cmd.arg(target().skill_prompt(session.skill, session.args));
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::default_sizes;

    fn args(session: &SkillSession<'_>) -> Vec<String> {
        skill_command(Path::new("pi"), session, &default_sizes())
            .get_args()
            .map(|a| a.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn interactive_is_pi_named_for_the_session_with_the_skill_command_as_prompt() {
        let ids = ["abc".to_string()];
        let extra = ["--thinking".to_string(), "high".to_string()];
        let session = SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args: &ids,
            model: None,
            extra_args: &extra,
        };
        assert_eq!(
            args(&session),
            [
                "--name",
                "Resolve Gage issues",
                "--thinking",
                "high",
                "/skill:gage-resolve abc"
            ]
        );
    }

    #[test]
    fn a_size_resolves_to_its_model_and_a_name_passes_through() {
        let session = |model| SkillSession {
            name: "Resolve",
            skill: "resolve",
            args: &[],
            model,
            extra_args: &[],
        };
        assert_eq!(
            args(&session(Some("small"))),
            [
                "--name",
                "Resolve",
                "--model",
                "anthropic/claude-haiku-4-5",
                "/skill:gage-resolve"
            ]
        );
        assert_eq!(
            args(&session(Some("openai/gpt-6.1-terra")))[3],
            "openai/gpt-6.1-terra"
        );
        assert_eq!(
            args(&session(None)),
            ["--name", "Resolve", "/skill:gage-resolve"]
        );
    }
}
