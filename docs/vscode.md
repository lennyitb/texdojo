# VS Code with LaTeX Workshop

LaTeX Workshop calls the `texdojo` CLI as its build tool. The CLI uploads changed files, streams the compile log, and downloads the PDF, `.log` and `.synctex.gz` next to your `.tex` file. LaTeX Workshop then shows the PDF and parses errors as if it had compiled locally, and SyncTeX jumps work because the CLI rewrites the container paths to your local ones.

## 1. Install the CLI

From a release (macOS on Apple silicon shown; the repo is private, so use `gh`):

```sh
gh release download -R lennyitb/texdojo -p 'texdojo-aarch64-apple-darwin.tar.gz'
tar xzf texdojo-aarch64-apple-darwin.tar.gz
sudo install texdojo /usr/local/bin/
```

Or with Rust installed: `cargo install --git https://github.com/lennyitb/texdojo texdojo-cli`.

## 2. Log in

```sh
texdojo login https://lenny.zone/texdojo      # paste the token when asked
texdojo status
```

The login is saved in `~/Library/Application Support/texdojo/login.toml` (macOS) or `~/.config/texdojo/login.toml` (Linux). `TEXDOJO_URL` and `TEXDOJO_TOKEN` override it.

## 3. Add the recipe

In your VS Code user settings (or a project's `.vscode/settings.json`, see [`examples/vscode/settings.json`](../examples/vscode/settings.json)):

```json
{
  "latex-workshop.latex.tools": [
    {
      "name": "texdojo",
      "command": "/usr/local/bin/texdojo",
      "args": ["build", "%DOC_EXT%"],
      "env": {}
    }
  ],
  "latex-workshop.latex.recipes": [
    { "name": "TeX dojo", "tools": ["texdojo"] }
  ],
  "latex-workshop.latex.recipe.default": "first",
  "latex-workshop.latex.autoBuild.run": "onSave",
  "latex-workshop.latex.autoClean.run": "never",
  "latex-workshop.latex.outDir": "%DIR%",
  "latex-workshop.view.pdf.viewer": "tab",
  "latex-workshop.synctex.afterBuild.enabled": true
}
```

Use the absolute path to `texdojo`: VS Code started from the Dock doesn't always see your shell's `PATH`.

## How it maps

- **Project root** is the folder of the root `.tex` file (LaTeX Workshop resolves `% !TEX root`). Everything under it is synced except dotfiles, `.gitignore`d files, anything in a `.texdojoignore` file, build output, and files over 100 MB.
- **Environment:** the first build creates one on the server and saves its id in `.texdojo/env.json` (which ignores itself in git). Later builds reuse it, so latexmk only reruns what changed.
- **Engine:** LuaLaTeX by default. `texdojo build --engine pdflatex main.tex` switches it, and the environment remembers.
- **`latexmkrc`** files are ignored on the server (they are Perl and would bypass shell-escape limits). Things like lennylab's `$pdf_mode = 4` are covered by the engine setting.

## Other commands

```sh
texdojo sync main.tex                         # upload without compiling
texdojo exec main.tex -- kpsewhich lennylab.cls
texdojo exec main.tex -- latexmk -C           # clean build output on the server
texdojo envs                                  # list environments
texdojo destroy                               # delete this folder's environment
texdojo classes sync                          # rebuild the image with the latest class repos
```
