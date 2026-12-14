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
