//! The owner's house style guide.
//!
//! The owner keeps a style guide in the document whose short name is `house-style`, in
//! its `STYLE.md`: the look they want for documents, classes and one-off files. Claude
//! gets it automatically: editor chats have it in their system prompt, and MCP clients
//! in the server's instructions. Editing the file changes what the next chat or MCP
//! connection sees; nothing else needs updating.

use crate::db;
use crate::docs::with_repo;
use crate::gitrepo;
use crate::SharedState;
use tracing::warn;

/// The style guide document's short name.
pub const STYLE_DOC: &str = "house-style";
/// The guide's file in that document.
pub const STYLE_FILE: &str = "STYLE.md";
/// Most bytes of the guide passed on; a longer guide is cut at a line break.
const MAX_BYTES: usize = 24 * 1024;

/// `STYLE.md` at the head of the `house-style` document's main line, or `None` when
/// there is no such document, no such file, or it is empty.
pub async fn guide(state: &SharedState) -> Option<String> {
    let doc = match db::get_document(&state.db, STYLE_DOC).await {
        Ok(Some(d)) if d.slug == STYLE_DOC && !d.archived => d,
        Ok(_) => return None,
        Err(e) => {
            warn!("house style lookup failed: {e:#}");
            return None;
        }
    };
    let text = with_repo(state, &doc.id, |repo| {
        let Some(head) = gitrepo::head(repo)? else {
            return Ok(None);
        };
        gitrepo::read_file(repo, head, STYLE_FILE)
    })
    .await;
    match text {
        Ok(Some(b)) => {
            let t = trim(String::from_utf8_lossy(&b).into_owned());
            (!t.trim().is_empty()).then_some(t)
        }
        Ok(None) => None,
        Err(e) => {
            warn!("reading the house style guide failed: {e:#}");
            None
        }
    }
}

/// The guide cut to [`MAX_BYTES`] at a line break, with a note when it was cut.
fn trim(text: String) -> String {
    if text.len() <= MAX_BYTES {
        return text;
    }
    let mut end = MAX_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').unwrap_or(end);
    format!(
        "{}\n\n[The rest of {STYLE_FILE} is cut here; read it in the {STYLE_DOC} document.]\n",
        &text[..end]
    )
}

/// The guide as a section to add to Claude's instructions, or "" when there is none.
pub fn section(guide: Option<&str>) -> String {
    let Some(g) = guide else {
        return String::new();
    };
    format!(
        "\n\n# The owner's house style\n\n\
The owner keeps a house style guide in the TeX dojo document `{STYLE_DOC}`, file `{STYLE_FILE}`, copied below. \
Follow it whenever you write or restyle a document, a document class, or a one-off file, and whenever the owner asks for something \"in my usual style\". \
Where a document's own class or preamble already decides something, follow the document. \
When the owner tells you a new rule for their style, or that you got their style wrong, offer to add it to {STYLE_FILE} in `{STYLE_DOC}`.\n\n\
<house-style>\n{}\n</house-style>\n",
        g.trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_guide_adds_nothing() {
        assert_eq!(section(None), "");
    }

    #[test]
    fn guide_is_wrapped() {
        let s = section(Some("# Style\n- No indents.\n"));
        assert!(s.contains("<house-style>\n# Style\n- No indents.\n</house-style>"));
        assert!(s.contains("`house-style`"));
    }

    #[test]
    fn long_guides_are_cut_at_a_line() {
        let line = "é".repeat(50) + "\n";
        let long = line.repeat(MAX_BYTES / line.len() + 10);
        let t = trim(long);
        assert!(t.len() < MAX_BYTES + 200);
        assert!(t.contains("is cut here"));
        assert!(t
            .split("\n\n[The rest")
            .next()
            .unwrap()
            .ends_with(&"é".repeat(50)));
    }
}
