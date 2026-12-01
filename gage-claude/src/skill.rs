//! Builder for the Claude Code session that runs a Gage skill, shared
//! by `gage resolve` and the scan view's resolve action.

use std::io;
use std::path::Path;
use std::process::Command;

use gage_session::SkillSession;

use crate::plugin::target;
use crate::proc::find_claude;

/// The `claude` command that runs `session`. The session is named and
/// takes no permission flags, since the user answers prompts. `model`
/// maps to `--model`; `None` passes none, so claude applies its own
/// model resolution. The extra arguments pass to claude verbatim,
/// ahead of the prompt, which is the skill's slash command.
pub(crate) fn skill_command(session: &SkillSession<'_>) -> io::Result<Command> {
    let claude_bin = find_claude()?;
    Ok(build_skill_command(&claude_bin, session))
}

fn build_skill_command(claude_bin: &Path, session: &SkillSession<'_>) -> Command {
    let mut cmd = Command::new(claude_bin);
    cmd.arg("-n").arg(session.name);
    if let Some(model) = session.model {
        cmd.arg("--model").arg(model);
    }
    cmd.args(session.extra_args);
    cmd.arg(target().skill_prompt(session.skill, session.args));
    cmd
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn session<'a>(
        args: &'a [String],
        model: Option<&'a str>,
        extra: &'a [String],
    ) -> SkillSession<'a> {
        SkillSession {
            name: "Resolve Gage issues",
            skill: "resolve",
            args,
            model,
            extra_args: extra,
        }
    }

    fn args(session: &SkillSession<'_>) -> Vec<String> {
        build_skill_command(Path::new("claude"), session)
            .get_args()
            .map(|a| a.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn interactive_names_the_session_and_passes_no_model_when_none_given() {
        let ids = ["abc".to_string()];
        let extra = ["--verbose".to_string()];
        let args = args(&session(&ids, None, &extra));
        assert_eq!(
            args,
            [
                "-n",
                "Resolve Gage issues",
                "--verbose",
                "/gage:resolve abc"
            ]
        );
    }

    #[test]
    fn given_model_passes_model_arg_before_extra_args() {
        let ids = ["abc".to_string()];
        let extra = ["--verbose".to_string()];
        assert_eq!(
            args(&session(&ids, Some("claude-opus-4-8"), &extra)),
            [
                "-n",
                "Resolve Gage issues",
                "--model",
                "claude-opus-4-8",
                "--verbose",
                "/gage:resolve abc"
            ]
        );
    }

    #[test]
    fn program_is_claude_bin() {
        let cmd = build_skill_command(Path::new("/opt/claude"), &session(&[], None, &[]));
        assert_eq!(cmd.get_program(), OsStr::new("/opt/claude"));
    }
}
