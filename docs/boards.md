# Snippet boards

A snippet board is a file inside a document, `.snippets/<name>.tex`, that holds
variants of something (a chart, a figure, an equation) as `\snippet{title}` blocks.
It builds with the document's own preamble, class, macros and files, so a variant looks
exactly as it will in the document, and each variant comes out as its own small,
cropped page. The document's own build ignores boards. A document can have any
number of them, and they never show up as documents of their own.

```latex
% texdojo-board: file=main.tex label=fig:sweep env=figure line=70 hash=1a2b3c4d
% Variants of fig:sweep. ...
\pgfplotsset{every axis/.append style={thick}}   % setup for every variant

\snippet{Original}
\begin{tikzpicture} ... \end{tikzpicture}

\snippet{Log axis, annotated}
\begin{tikzpicture} ... \end{tikzpicture}
```

- **Linked boards** start with a `% texdojo-board:` line naming the figure they were
  made from (its `\label`, or its place and a hash of its body). They build at that
  figure's width (`\linewidth`, the full width for `figure*`, `\marginparwidth` for
  margin figures), show a read-only **Current** tile with the figure as the document has
  it now, and can **promote** a variant back into the figure.
- **Setup:** lines before the first `\snippet` run before every variant.
  `\usepackage`, `\usetikzlibrary` and `\usepgfplotslibrary` lines there are moved
  into the preamble. Definitions in the document's body above a linked figure
  (`\newcommand`, `\pgfplotsset`, `\tikzset`, ...) are carried over too.
- **Promoting** replaces the figure's body and keeps its caption, label and placement.
  When the body is a single `\input{plots/x}`, the variant goes into `plots/x.tex` and
  the main file is untouched. It refuses when the figure was edited since the board was
  made (or last promoted into), unless forced. The board records what was promoted.
- **Builds** run in a lane of their own, beside the document's builds, one engine run
  with no latexmk. A warm engine keeps the document's preamble loaded between builds,
  so an edit shows in about a second; changing the preamble, `texdojo.toml` or any file
  other than the main file and the boards restarts it. The last 3 builds of each board
  are kept.

## Using them

| | |
| --- | --- |
| Editor | `␣S` on a figure makes a board from it; `␣s` goes to the last board and back; buttons on each page; `:Boards`, `:Promote` and the rest in the command palette |
| MCP | `new_board`, `compile` and `view_pdf` with `board`, `promote_snippet` |
| In a session | `texdojo board new --from <label>`, `texdojo board build <name>`, `texdojo board promote <name> <title>`, `texdojo board help` |
| CLI | `texdojo board ls / new / build [--pdf out.pdf] / promote / rm` |

## API

| Request | |
| --- | --- |
| `GET /documents/{id}/boards[?rev=]` | The boards: name, path, link, snippet titles |
| `POST /documents/{id}/boards[?dry_run=true]` | New board: `{name?, label?, line?, end_line?, file?}`; returns `{board, commit, text}` |
| `DELETE /documents/{id}/boards/{name}` | Delete one |
| `POST /documents/{id}/boards/{name}/build[?rev=]` | Build it; ndjson events like a document build |
| `GET /documents/{id}/boards/{name}/build[?rev=]` | The kept build: snippets with page, ink box, crop offset, errors; `current: true` marks the Current tile |
| `GET /documents/{id}/boards/{name}/pdf[?rev=&page=]` | The cropped PDF, or one page |
| `POST /documents/{id}/boards/{name}/promote` | `{snippet, force?, dry_run?}`; returns `{changes: [{path, text}], commit, message}`; 409 when the figure changed since |

Creating, deleting and promoting commit on main and are for the owner; with `dry_run`
they only return the new texts (the editor applies them to its buffers so Undo works).
Agents do the same in their working copy. The change feed sends
`{"type":"board","name":...,"commit":...,"ok":...}` when any board build ends.
