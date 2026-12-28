//! Local retained Viewer documents and native overlay state.
//!
//! `window` owns the shell's surfaces, off-thread preparation, native result
//! draining, deadlines, selection and window-relative pane geometry. Component
//! popup/dialog state and native pickers cover the selected surface before paint.
//! A local message can only request viewer dismissal. Document links follow the
//! Iced Viewer network/navigation policy; a remote Page has its own login store and policy.
pub(crate) mod actions;
pub(crate) mod client;
pub(crate) mod focus;
pub mod host;
pub mod overlay;
mod session;
pub(crate) mod visual;
pub(crate) mod window;

use std::path::{Path, PathBuf};

/// How a text file's page looks beyond light or dark.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TextLook {
    pub font: f32,
    /// The highlight behind selected text, as `0xrrggbb`.
    pub selection: u32,
}

impl TextLook {
    pub(crate) fn current(cx: &gpui::App) -> Self {
        let dark = gpui_component::Theme::global(cx).mode.is_dark();
        Self {
            font: crate::theme::font_sizes(cx).ui,
            selection: crate::theme::selection_rgb(crate::theme::selection_color(cx), dark),
        }
    }

    #[cfg(test)]
    fn standard(dark: bool) -> Self {
        Self {
            font: crate::theme::UI_FONT_SIZE,
            selection: crate::theme::selection_rgb(Default::default(), dark),
        }
    }

    /// WebKit lightens a fully opaque selection color; one step less is exact.
    fn selection_css(self) -> String {
        format!("#{:06x}fe", self.selection)
    }

    /// Markdown pages come styled from core; HTML files keep their own colors.
    fn page(self, path: &Path, html: String) -> String {
        let markdown = path.extension().is_some_and(|extension| {
            ["md", "markdown"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
        if !markdown {
            return html;
        }
        format!(
            "{html}<style>::selection{{background:{}}}</style>",
            self.selection_css()
        )
    }
}

/// Captured origin; a completion must never consult a replacement active pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub workspace: u64,
    pub pane: u64,
    pub source: PathBuf,
}

#[derive(Debug)]
pub struct Document {
    html: String,
    text: String,
    signature: Option<gitterm_core::content::FileVersionSignature>,
    /// A remote HTTP(S) Page, loaded by URL instead of `html`.
    page_url: Option<String>,
}

fn request_signature(
    signature: gitterm_core::content::FileVersionSignature,
) -> Option<gitterm_core::remote::protocol::v6::FileSignature> {
    Some(gitterm_core::remote::protocol::v6::FileSignature {
        size: signature.file_len,
        mtime_seconds: (signature.modified_unix_nanos / 1_000_000_000)
            .try_into()
            .ok()?,
        mtime_nanoseconds: (signature.modified_unix_nanos % 1_000_000_000) as u32,
    })
}

impl Document {
    /// Run on a worker. Keep core size limits, Markdown assets and optional
    /// Excalidraw validation; a failed/unsupported read is an explicit error.
    #[cfg(test)]
    pub fn local_file(root: &Path, relative: &Path, dark: bool) -> Result<Self, String> {
        Self::local_file_with_look(root, relative, dark, TextLook::standard(dark))
    }

    #[cfg(test)]
    pub(super) fn local_file_with_look(
        root: &Path,
        relative: &Path,
        dark: bool,
        look: TextLook,
    ) -> Result<Self, String> {
        let load = gitterm_core::content::collect_contained_file_load(0, root, relative, dark)
            .map_err(|e| format!("Cannot preview {}: {e}", root.join(relative).display()))?;
        if let Some(html) = load.webview_content {
            return Ok(Self {
                html: look.page(relative, html),
                text: load.file_content,
                signature: load.file_signature,
                page_url: None,
            });
        }
        if actions::is_rendered(relative) {
            return Err(format!(
                "Cannot preview {}: {}",
                relative.display(),
                load.file_preview_notice
                    .as_deref()
                    .unwrap_or("invalid or unsupported retained content")
            ));
        }
        let path = root.join(relative);
        // Core owns truncation and preview notices. Verify failed/invalid reads
        // explicitly because an empty core text payload can also be an empty file.
        std::fs::File::open(&path).map_err(|error| format!("Read {}: {error}", path.display()))?;
        if let Some(path) = &load.image_path {
            let bytes =
                std::fs::read(path).map_err(|error| format!("Read {}: {error}", path.display()))?;
            return Ok(Self::image(path, &bytes, dark, load.file_signature));
        }
        if load.file_content.is_empty() && std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return Err(format!(
                "Cannot preview {}: binary or invalid text",
                path.display()
            ));
        }
        Self::text_load(&path, load, dark, look)
    }

    #[cfg(test)]
    pub(crate) fn remote_file(
        source: &crate::remote_client::source::RemoteSource,
        path: &Path,
        dark: bool,
        look: TextLook,
    ) -> Result<Self, String> {
        let content = source
            .client
            .source_read(&source.spec, path.to_string_lossy().into_owned());
        let load =
            gitterm_core::content::shape_source_file_load(0, path.to_path_buf(), content, dark);
        if let Some(html) = load.webview_content {
            return Ok(Self {
                html: look.page(path, html),
                text: load.file_content,
                signature: None,
                page_url: None,
            });
        }
        Self::text_load(path, load, dark, look)
    }

    pub(super) fn from_agent(
        path: &Path,
        file: gitterm_core::remote::content::FileBytes,
        local: bool,
        dark: bool,
        look: TextLook,
    ) -> Result<Self, String> {
        use gitterm_core::content::{
            FileLoadSnapshot, FileVersionSignature, MAX_FULL_TEXT_LOAD_BYTES,
            apply_large_text_preview, is_image_file, source::SourceFileContent,
        };
        let signature = file.signature.as_ref().and_then(|signature| {
            let seconds = u128::try_from(signature.mtime_seconds).ok()?;
            Some(FileVersionSignature {
                modified_unix_nanos: seconds * 1_000_000_000
                    + u128::from(signature.mtime_nanoseconds),
                file_len: signature.size,
            })
        });
        if local && is_image_file(path) {
            if file.truncated {
                use gitterm_core::{
                    content::MAX_IMAGE_PREVIEW_BYTES, remote::content::UPDATE_AGENT,
                };
                return Err(if file.total_size > MAX_IMAGE_PREVIEW_BYTES {
                    "This image exceeds the 64 MiB preview limit."
                } else {
                    UPDATE_AGENT
                }
                .into());
            }
            return Ok(Self::image(path, &file.bytes, dark, signature));
        }
        if local && !actions::is_rendered(path) && file.total_size > MAX_FULL_TEXT_LOAD_BYTES {
            let mut load = FileLoadSnapshot {
                tab_id: 0,
                path: path.to_owned(),
                file_signature: signature,
                file_content: String::new(),
                image_path: None,
                webview_content: None,
                file_preview_notice: None,
            };
            apply_large_text_preview(&mut load, &file.bytes, file.total_size);
            return Self::text_load(path, load, dark, look);
        }
        if local
            && std::str::from_utf8(&file.bytes)
                .is_err_and(|error| !file.truncated || error.error_len().is_some())
        {
            return Err("Cannot preview binary or invalid text.".into());
        }
        let mut load = gitterm_core::content::shape_source_file_load(
            0,
            path.to_owned(),
            Ok(SourceFileContent {
                data: file.bytes,
                total_size: file.total_size,
                truncated: file.truncated,
            }),
            dark,
        );
        load.file_signature = signature;
        if let Some(html) = load.webview_content {
            return Ok(Self {
                html: look.page(path, html),
                text: load.file_content,
                signature,
                page_url: None,
            });
        }
        if local && actions::is_rendered(path) {
            return Err(load
                .file_preview_notice
                .unwrap_or_else(|| "Invalid or unsupported retained content.".into()));
        }
        Self::text_load(path, load, dark, look)
    }

    fn image(
        path: &Path,
        bytes: &[u8],
        dark: bool,
        signature: Option<gitterm_core::content::FileVersionSignature>,
    ) -> Self {
        use base64::Engine as _;
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mime = match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "ico" => "image/x-icon",
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            _ => unreachable!("core classifies supported image formats"),
        };
        let background = if dark { "#1e1e2e" } else { "#eff1f5" };
        Self {
            html: format!(
                "<!doctype html><html><meta charset=\"utf-8\"><body style=\"margin:0;padding:16px;background:{background};text-align:center\"><img alt=\"Image preview\" style=\"max-width:100%;object-fit:contain\" src=\"data:{mime};base64,{}\"></body></html>",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            ),
            text: String::new(),
            signature,
            page_url: None,
        }
    }

    fn text_load(
        path: &Path,
        load: gitterm_core::content::FileLoadSnapshot,
        dark: bool,
        look: TextLook,
    ) -> Result<Self, String> {
        let escape = gitterm_core::file_page::html_escape;
        let (font, selection) = (look.font, look.selection_css());
        let (background, foreground, muted) = if dark {
            ("#1e1e2e", "#cdd6f4", "#9399b2")
        } else {
            ("#eff1f5", "#4c4f69", "#7c7f93")
        };
        let (highlighted, syntax_notice) =
            gitterm_core::content::syntax::build_syntax_highlight_lines(
                path,
                &load.file_content,
                dark,
            );
        let mut body = String::new();
        for notice in [
            load.file_preview_notice.as_deref(),
            syntax_notice.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            body.push_str(&format!("<p>{}</p>", escape(notice)));
        }
        let total_lines = load.file_content.lines().count();
        let limit = gitterm_core::content::syntax::MAX_FILE_VIEW_RENDER_LINES;
        if total_lines > limit {
            body.push_str(&format!("<p>Rendering first {limit} of {total_lines} lines ({} hidden) for performance.</p>", total_lines - limit));
        }
        body.push_str("<div class=\"source\">");
        for (i, line) in load.file_content.lines().take(limit).enumerate() {
            body.push_str(&format!("<div class=\"line\" data-line=\"{:4}\">", i + 1));
            if let Some(line) = highlighted.as_ref().and_then(|lines| lines.get(i)) {
                for segment in &line.segments {
                    let [r, g, b] = segment.color;
                    body.push_str(&format!(
                        "<span style=\"color:#{r:02x}{g:02x}{b:02x}\">{}</span>",
                        escape(&segment.text)
                    ));
                }
            } else {
                body.push_str(&escape(if line.is_empty() { " " } else { line }));
            }
            body.push_str("</div>");
        }
        if total_lines > limit {
            body.push_str(&format!(
                "<p>... {} additional lines not rendered</p>",
                total_lines - limit
            ));
        }
        if load.file_content.is_empty() && load.file_preview_notice.is_none() {
            body.push_str("(empty file)");
        }
        body.push_str("</div>");
        Ok(Self {
            html: format!(
                "<!doctype html><html><meta charset=\"utf-8\"><style>body{{margin:0;background:{background};color:{foreground};font:{font}px/1.3 monospace}}.source{{padding:8px}}.line{{white-space:pre;padding:1px 4px;min-width:max-content}}.line::before{{content:attr(data-line);color:{muted};margin-right:1ch}}::selection{{background:{selection}}}p{{padding:6px 10px;margin:0}}span{{font-family:monospace}}</style><body>{body}</body></html>"
            ),
            text: load.file_content,
            signature: load.file_signature,
            page_url: None,
        })
    }

    /// A local plans document, with the same relative-path and canonical-root
    /// checks as core plans routes. The captured root must change with workspace.
    /// No HTTP listener or ambient cwd/config lookup is started by this adapter.
    #[cfg(test)]
    pub fn plan(root: &Path, relative: &str, dark: bool) -> Result<Self, String> {
        if !gitterm_core::plans::is_safe_relative_md_path(relative) {
            return Err(format!("Invalid plan path: {relative}"));
        }
        Self::local_file(root, Path::new(relative), dark)
    }

    pub(crate) fn plans_viewer(html: String) -> Self {
        Self {
            html,
            text: String::new(),
            signature: None,
            page_url: None,
        }
    }

    /// A remote Page. Only HTTP(S) URLs are accepted.
    pub fn page(url: &str) -> Result<Self, String> {
        gitterm_core::page_store::browser_url(url)?;
        Ok(Self {
            html: String::new(),
            text: String::new(),
            signature: None,
            page_url: Some(url.to_owned()),
        })
    }

    pub fn html(&self) -> &str {
        &self.html
    }

    pub fn page_url(&self) -> Option<&str> {
        self.page_url.as_deref()
    }
}

#[cfg(test)]
mod interactions_tests;
#[cfg(test)]
mod tests;
