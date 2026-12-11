//! Follow-up drafts on macOS. Mail and Calendar open a private `.eml` or
//! `.ics` file through `NSWorkspace`; Reminders are created by an AppleScript
//! that goes to `osascript` on stdin. No draft or task text is ever in argv.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use broscribe_platform::follow_up::{
    CalendarInviteDraft, EmailDraft, TaskDraft, stage_calendar_invite, stage_mail_draft,
};
use broscribe_platform::{Error, FollowUpLauncher, Result};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};

pub struct MacFollowUpLauncher {
    cache_dir: PathBuf,
}

impl MacFollowUpLauncher {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }
}

impl FollowUpLauncher for MacFollowUpLauncher {
    fn open_mail_draft(&self, draft: &EmailDraft) -> Result<()> {
        open_staged(&stage_mail_draft(&self.cache_dir, draft)?)
    }

    fn open_calendar_invite(&self, draft: &CalendarInviteDraft, filename_stem: &str) -> Result<()> {
        open_staged(&stage_calendar_invite(
            &self.cache_dir,
            draft,
            filename_stem,
        )?)
    }

    fn supports_native_reminders(&self) -> bool {
        true
    }

    /// Blocks while macOS asks for Automation access to Reminders, so call it
    /// off the UI thread.
    fn create_reminders(&self, tasks: &[TaskDraft]) -> Result<usize> {
        let script = reminders_script(tasks)?;
        let mut child = osascript_command()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| Error::Internal("osascript has no input".into()))?
            .write_all(script.as_bytes())?;
        let output = child.wait_with_output()?;
        if output.status.success() {
            Ok(tasks.len())
        } else {
            Err(reminders_error(&output.stderr))
        }
    }
}

fn open_staged(path: &Path) -> Result<()> {
    let path = path
        .to_str()
        .ok_or_else(|| Error::InvalidInput("the draft path is not valid text".into()))?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    if NSWorkspace::sharedWorkspace().openURL(&url) {
        Ok(())
    } else {
        Err(Error::Internal(
            "the system could not open the draft".into(),
        ))
    }
}

/// `osascript -` reads the script from stdin, so the command line is fixed.
fn osascript_command() -> Command {
    let mut command = Command::new("/usr/bin/osascript");
    command.arg("-");
    command
}

/// One `make new reminder` per task in the default list. Every task text is
/// an escaped AppleScript string literal.
fn reminders_script(tasks: &[TaskDraft]) -> Result<String> {
    if tasks.is_empty() {
        return Err(Error::InvalidInput("there are no tasks to add".into()));
    }
    let mut script = String::from("tell application \"Reminders\"\n");
    for task in tasks {
        if task.title.trim().is_empty() {
            return Err(Error::InvalidInput("a task has no title".into()));
        }
        let notes: Vec<String> = task
            .owner
            .iter()
            .map(|owner| format!("Owner: {owner}"))
            .chain(task.due.iter().map(|due| format!("Due: {due}")))
            .collect();
        let body = if notes.is_empty() {
            String::new()
        } else {
            format!(", body:{}", applescript_string(&notes.join("\n")))
        };
        script.push_str(&format!(
            "make new reminder with properties {{name:{}{body}}}\n",
            applescript_string(&task.title)
        ));
    }
    script.push_str("end tell\n");
    Ok(script)
}

/// A double-quoted AppleScript literal: `\` and `"` escaped, line breaks as
/// `\n`, other control characters dropped.
fn applescript_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Classifies `osascript`'s stderr without repeating it, since a failed
/// script's message can quote task text.
fn reminders_error(stderr: &[u8]) -> Error {
    let stderr = String::from_utf8_lossy(stderr);
    if stderr.contains("(-1743)") || stderr.contains("Not authorized") {
        Error::Unsupported(
            "BroScribe may not control Reminders; allow it under System Settings › Privacy & Security › Automation".into(),
        )
    } else {
        Error::Internal("Reminders could not add the tasks".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(title: &str, owner: Option<&str>, due: Option<&str>) -> TaskDraft {
        TaskDraft {
            title: title.into(),
            owner: owner.map(Into::into),
            due: due.map(Into::into),
        }
    }

    #[test]
    fn script_carries_every_task_as_an_escaped_literal() {
        let script = reminders_script(&[
            task("Send \"notes\" \\ today", Some("Ada"), Some("Friday")),
            task("Line one\nLine two\u{7}", None, None),
        ])
        .unwrap();
        assert_eq!(
            script,
            "tell application \"Reminders\"\n\
             make new reminder with properties {name:\"Send \\\"notes\\\" \\\\ today\", body:\"Owner: Ada\\nDue: Friday\"}\n\
             make new reminder with properties {name:\"Line one\\nLine two\"}\n\
             end tell\n"
        );
    }

    #[test]
    fn a_task_cannot_break_out_of_its_literal() {
        let script = reminders_script(&[task("x\"} \n do shell script \"id", None, None)]).unwrap();
        assert_eq!(script.lines().count(), 3, "{script}");
        assert!(script.contains(r#"{name:"x\"} \n do shell script \"id"}"#));
    }

    #[test]
    fn empty_lists_and_blank_titles_are_refused() {
        assert_eq!(reminders_script(&[]).unwrap_err().code(), "invalid_input");
        assert_eq!(
            reminders_script(&[task("  ", None, None)])
                .unwrap_err()
                .code(),
            "invalid_input"
        );
    }

    #[test]
    fn the_command_line_never_carries_text() {
        let command = osascript_command();
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(command.get_program(), "/usr/bin/osascript");
        assert_eq!(args, ["-"]);
    }

    #[test]
    fn denied_automation_is_unsupported_and_other_failures_hide_stderr() {
        let denied = reminders_error(
            b"execution error: Not authorized to send Apple events to Reminders. (-1743)",
        );
        assert_eq!(denied.code(), "unsupported");
        let other = reminders_error(b"syntax error: secret task text");
        assert_eq!(other.code(), "internal");
        assert!(!other.to_string().contains("secret"));
    }

    #[test]
    fn reminders_are_supported_and_empty_lists_are_refused_before_osascript() {
        let launcher = MacFollowUpLauncher::new(PathBuf::from("/nonexistent"));
        assert!(launcher.supports_native_reminders());
        assert_eq!(
            launcher.create_reminders(&[]).unwrap_err().code(),
            "invalid_input"
        );
    }
}
