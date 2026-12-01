//! Builder for the Codex session that runs a Gage skill, shared by
//! `gage resolve` and the scan view's resolve action.

use std::path::Path;
use std::process::Command;

use gage_session::{ModelSizes, SkillSession};

use crate::plugin::target;

/// The `codex` command that runs `session`. The prompt is the skill's
/// mention and its arguments. The user answers what the session asks,
/// and Codex has no option that names a session, so the session's
/// display name is not used. A model that is a size resolves under
/// `sizes`; no model passes none, so Codex uses its own. The extra
/// arguments pass to `codex` verbatim, ahead of the prompt.
pub(crate) fn skill_command(
    codex: &Path,
    session: &SkillSession<'_>,
    sizes: &ModelSizes,
) -> Command {
    let mut cmd = Command::new(codex);
    if let Some(model) = session.model {
        cmd.arg("--model").arg(sizes.get(model).unwrap_or(model));
    }
    cmd.args(session.extra_args);
    cmd.arg(target().skill_prompt(session.skill, session.args));
    cmd
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;
    use crate::model::default_sizes;

    fn args(session: &SkillSession<'_>) -> Vec<String> {
        skill_command(Path::new("codex"), session, &default_sizes())
            .get_args()
            .map(|a| a.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn interactive_is_codex_with_the_skill_mention_as_prompt() {
        let ids = ["abc".to_string()];
        let extra = ["--search".to_string()];
        let session = SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args: &ids,
            model: None,
            extra_args: &extra,
        };
        assert_eq!(args(&session), ["--search", "$gage:resolve abc"]);
    }

    #[test]
    fn a_size_resolves_to_its_model_and_a_name_passes_through() {
        let session = |model| SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args: &[],
            model: Some(model),
            extra_args: &[],
        };
        assert_eq!(
            args(&session("small")),
            ["--model", "gpt-6-luna", "$gage:resolve"]
        );
        assert_eq!(
            args(&session("gpt-5.6-terra")),
            ["--model", "gpt-5.6-terra", "$gage:resolve"]
        );
    }

    #[test]
    fn program_is_the_codex_binary() {
        let session = SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args: &[],
            model: None,
            extra_args: &[],
        };
        let cmd = skill_command(Path::new("/opt/codex"), &session, &default_sizes());
        assert_eq!(cmd.get_program(), OsStr::new("/opt/codex"));
    }
}
