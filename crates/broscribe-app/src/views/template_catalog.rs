//! Shared template definition reads for Meeting and Settings.

use crate::jobs::{core_user_text, failure_text};
use broscribe_core::templates::{self, Template};

pub(super) fn list_templates(
    data_dir: &std::path::Path,
) -> std::result::Result<Vec<Template>, String> {
    templates::list(data_dir).map_err(|e| {
        tracing::warn!(code = e.code(), "reading the templates");
        failure_text("Couldn't load the templates.", &core_user_text(&e), "")
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    /// A synthetic `broscribe`: argv to `args.log`, stdin of `--stdin`
    /// commands to `stdin.log` and of `--spec-stdin` to `spec.json`;
    /// `providers list` lists one usable provider; `templates edit` answers
    /// `template_changed` (writing nothing, like the CLI's baseline check)
    /// while `template-changed` exists, else `edit-reply.json` when present.
    pub(crate) fn synthetic_cli(dir: &Path) -> PathBuf {
        use crate::test_support::{ps_path, ps_str, write_cli};
        let d = dir.display();
        let file = |name: &str| ps_path(&dir.join(name));
        let ps = format!(
            "fx_log_args {args_log};\
             if($all -clike '*--stdin*' -or $all -clike '*--instructions-stdin*'){{fx_append_stdin {stdin_log};fx_append {stdin_log} ([string][char]10)}}\
             elseif($all -clike '*--spec-stdin*'){{fx_save_stdin {spec}}};\
             $w=fx_words 4,5;\
             if($w -ceq 'providers list'){{if(fx_exists {provider_reply}){{fx_cat {provider_reply}}}else{{fx_print {providers}}}}}\
             elseif($w -ceq 'providers models'){{fx_print {models}}}\
             elseif($w -clike 'export *' -and (fx_exists {export_fail})){{fx_print {export_error};exit 1}}\
             elseif($w -ceq 'templates edit'){{\
               if(fx_exists {changed}){{fx_print {changed_error};exit 1}};\
               if(fx_exists {edit_reply}){{fx_cat {edit_reply}}}else{{fx_print '{{}}'}}}}\
             else{{fx_print '{{}}'}}",
            args_log = file("args.log"),
            stdin_log = file("stdin.log"),
            spec = file("spec.json"),
            providers = ps_str(
                r#"{"providers":[{"id":"agent-a","name":"Synthetic Agent","purpose":"llm","runtime":"agent-cli","enabled":true,"consented":true,"provider_confirmation":"synthetic-agent-grant"}]}"#
            ),
            models = ps_str(r#"{"provider":"agent-a","source":"none","models":[]}"#),
            provider_reply = file("providers.json"),
            export_fail = file("export-failure"),
            export_error = ps_str(r#"{"error":{"code":"library_busy","message":"library busy"}}"#),
            changed = file("template-changed"),
            changed_error = ps_str(r#"{"error":{"code":"template_changed","message":"changed"}}"#),
            edit_reply = file("edit-reply.json"),
        );
        write_cli(
            &dir.join("synthetic-cli"),
            &format!(
                "printf '%s\\n' \"$*\" >> '{d}/args.log'\n\
                 case \"$*\" in *--stdin*|*--instructions-stdin*) cat >> '{d}/stdin.log'; printf '\\n' >> '{d}/stdin.log' ;; *--spec-stdin*) cat > '{d}/spec.json' ;; esac\n\
                 case \"$4 $5\" in\n\
                 'providers list') if [ -f '{d}/providers.json' ]; then cat '{d}/providers.json'; else printf '{{\"providers\":[{{\"id\":\"agent-a\",\"name\":\"Synthetic Agent\",\"purpose\":\"llm\",\"runtime\":\"agent-cli\",\"enabled\":true,\"consented\":true,\"provider_confirmation\":\"synthetic-agent-grant\"}}]}}'; fi ;;\n\
                 'providers models') printf '{{\"provider\":\"agent-a\",\"source\":\"none\",\"models\":[]}}' ;;\n\
                 'export '*) if [ -f '{d}/export-failure' ]; then printf '{{\"error\":{{\"code\":\"library_busy\",\"message\":\"library busy\"}}}}'; exit 1; fi; printf '{{}}' ;;\n\
                 'templates edit') if [ -f '{d}/template-changed' ]; then printf '{{\"error\":{{\"code\":\"template_changed\",\"message\":\"changed\"}}}}'; exit 1; fi; if [ -f '{d}/edit-reply.json' ]; then cat '{d}/edit-reply.json'; else printf '{{}}'; fi ;;\n\
                 *) printf '{{}}' ;;\n\
                 esac\n"
            ),
            &ps,
        )
    }

    pub(crate) fn log(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }
}
