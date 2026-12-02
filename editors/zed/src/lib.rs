use zed_extension_api::{
    self as zed, serde_json, settings::LspSettings, LanguageServerId, Result,
};

const SERVER_NAME: &str = "fastapi-lsp";

struct FastApiLspExtension;

impl zed::Extension for FastApiLspExtension {
    fn new() -> Self {
        FastApiLspExtension
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let env = worktree.shell_env();

        if let Ok(lsp_settings) = LspSettings::for_worktree(SERVER_NAME, worktree) {
            if let Some(binary) = lsp_settings.binary {
                if let Some(path) = binary.path {
                    let args = binary.arguments.unwrap_or_else(|| vec!["lsp".to_string()]);
                    return Ok(zed::Command { command: path, args, env });
                }
            }
        }

        // Prefer an installed binary; otherwise run the PyPI package through uvx so users need
        // no manual download. `uvx` caches the package, so it starts fast after the first run.
        if let Some(binary) = worktree.which(SERVER_NAME) {
            return Ok(zed::Command {
                command: binary,
                args: vec!["lsp".to_owned()],
                env,
            });
        }
        let uvx = worktree
            .which("uvx")
            .ok_or_else(binary_not_found_message)?;
        Ok(zed::Command {
            command: uvx,
            args: vec![SERVER_NAME.to_owned(), "lsp".to_owned()],
            env,
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|s| s.initialization_options.clone())
            .unwrap_or_default();
        Ok(Some(settings))
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .ok()
            .and_then(|s| s.settings.clone())
            .unwrap_or_default();
        Ok(Some(settings))
    }
}

/// Message shown in Zed's LSP logs when neither the server binary nor `uvx` is available.
/// The extension never downloads the binary itself.
fn binary_not_found_message() -> String {
    format!(
        "{SERVER_NAME} was not found on your PATH, and neither was uvx.\n\
         Install uv (https://docs.astral.sh/uv/) so the extension can run it with `uvx {SERVER_NAME} lsp`,\n\
         or install the binary: `uv tool install {SERVER_NAME}`.\n\
         Repository: https://github.com/alex-oleshkevich/{SERVER_NAME}\n\
         Releases:   https://github.com/alex-oleshkevich/{SERVER_NAME}/releases"
    )
}

zed::register_extension!(FastApiLspExtension);
