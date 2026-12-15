# Document classes

A document class lives in TeX dojo as a **class document**: an ordinary document
whose kind is `class`. It holds `NAME.cls` (plus any `.sty`, `.clo`, `.bst`, fonts
or images it needs), a `test.tex`, a `texdojo.toml` with a `[class]` section and a
`CLASS.md` that tells agents how the class is laid out.

Other documents pick classes in their `texdojo.toml`:

```toml
[classes]
twocol = "main"      # pinned: the commit of main when you added it
memo   = "v1.2"      # a release tag
lab    = "live"      # always the newest commit, no pin (for working on a class)
```

The server records the commit each entry resolves to in `texdojo.lock`, so a
document keeps compiling the same way until you update it (`:ClassUpdate` in the
editor, `texdojo class update`, or the `set_document_class` MCP tool with
`update`). At build time the class files are mounted read-only at `/classes/NAME`
and found through `TEXINPUTS`; no image rebuild is needed.

A main file whose `\documentclass{NAME}` names a class document uses it even
without a `[classes]` entry, at its main line, and the build log says so.

## The class's own `texdojo.toml`

```toml
[class]
options   = ["10pt", "draft", "onecolumn,11pt"]   # each entry is a variant: those class options
specimens = ["two-column-paper", "math", "floats"]      # what to build by default
requires  = ["lennylab"]                                # other class documents it loads
```

Patch variants are files `.variants/NAME.tex`, loaded right after the class.

## Specimens

Eight built-in sample documents try a class out: `two-column-paper`, `lab-report`,
`math`, `floats`, `bibliography`, `front-matter`, `lists-code` and `stress`. Any
document can be a specimen too (give its slug): its `\documentclass` is swapped
for the class. Specimen builds report errors as `file:line` in the class,
warnings, and overfull/underfull boxes.

**Written for the class.** A class document can hold its own specimens in
`.specimens/NAME.tex`, for kinds of document the built-in ones don't cover (Claude
writes these when it needs them; see the class's `CLASS.md`). They're built with the
others by default; one named like a built-in replaces it for that class. Other files
in `.specimens/` are copied next to them.

**Working in any class.** Specimens don't load packages or define environments
themselves. A small interface, loaded right after the class, gives them
`\SpecimenUse{pkg,...}` (loads a package unless the class has it or it would clash,
such as `amssymb` under `unicode-math`), `\SpecimenTheorems` (the class's own
theorem environments when they are `\newtheorem` ones, TeX dojo's otherwise),
`\SpecimenBibliography` (biblatex, natbib or plain BibTeX, whichever the class uses),
`\SpecimenPara{n}` and `\specimenfigure`, plus fallbacks for `\affiliation`,
`\email`, `\keywords` and `abstract`.

**Partial builds.** A specimen is split into parts at `\section` and
`% specimen-part: NAME` lines (what comes before the first is the opening). When a
part fails in the class, it is replaced by a "skipped" box and the specimen is built
again, up to three times; a failing preamble line is commented out. A failing title
block is first tried with `\and` and `\thanks` taken out of the author list. Skipped
parts are reported with the error that caused them, since the fault can still be the
class's. Errors in the class file itself are never skipped. A PDF that TeX made in
spite of errors is kept too.

```sh
texdojo class specimens twocol --variants all --pdf out/
```

The specimen texts are original and CC0.

## GitHub

Each class can be linked to a GitHub repo and kept in sync both ways: every commit
in TeX dojo is pushed, and GitHub is fetched every two minutes. When GitHub moved
ahead, TeX dojo fast-forwards; when both changed, it merges, or marks the class
`conflict` for you to resolve (ours, theirs, or conflict markers to fix by hand).

The server needs its own token:

1. Create a fine-grained personal access token at
   <https://github.com/settings/personal-access-tokens/new>.
   Repository access: *All repositories* (so it can reach the repos it makes), or
   only the class repos if you create them yourself.
   Permissions: **Administration: read and write** (to create repos) and
   **Contents: read and write** (to push and fetch).
2. Put it in the server's `.env` as `TEXDOJO_GITHUB_TOKEN`. Set
   `TEXDOJO_GITHUB_OWNER` to an organization to create repos there instead of
   under your account.

Agents never see the token. An agent can ask for a release; you approve it in the
editor.

Without a token, public repos can still be imported read-only
(`texdojo class link owner/name`).

## Classes baked into the image

Repos in `TEXDOJO_CLASS_REPOS` are imported once as linked class documents, and
documents whose `\documentclass` names them are pinned to them. The image keeps
its baked copy, so nothing breaks while you move over.

## CLI

```sh
texdojo class                       # list
texdojo class new twocol --github   # make one (and its repo)
texdojo class link owner/repo       # import an existing class repo
texdojo class use twocol --doc paper [--ref v1.0|live]
texdojo class update --doc paper    # move pins forward
texdojo class release twocol 1.0
texdojo class sync twocol
```

## MCP

`list_classes`, `create_class`, `compile_specimens`, `view_specimen`,
`set_document_class` and `release_class` (files a request for the owner).
