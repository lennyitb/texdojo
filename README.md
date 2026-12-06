# TeX dojo

Compiles each LaTeX document in its own throwaway Docker container, built from one shared TeX Live image.

Status: **milestone 1, compile spike.** `texdojo-spike` runs `latexmk` on a local folder inside a hardened `texlive/texlive` container through the Docker Engine API ([bollard](https://crates.io/crates/bollard)). The server, CLI and VS Code integration come next.

## Try it

Needs Rust (stable) and a running Docker daemon.

```sh
cargo run --release -- examples/hello            # compiles examples/hello/main.tex
cargo run --release -- path/to/doc --main thesis.tex --engine pdflatex
```

The first run pulls `texlive/texlive:latest` (several GB). The PDF, `.log` and `.synctex.gz` land next to the source. The exit code is latexmk's, or 124 when the time limit kills the compile.

## What each compile container gets

- A fresh container from the shared image, removed when the compile ends (success, failure or timeout).
- The document folder mounted read-write at `/work`; nothing else from the host.
- No network (`--network none`), read-only root filesystem, all capabilities dropped, `no-new-privileges`, never root (runs as the folder's owner).
- Memory (swap capped to the same), CPU, PID and wall-clock limits (`--memory-mb`, `--cpus`, `--pids`, `--timeout`).
- A small `noexec` tmpfs at `/tmp` for `HOME` and the TeX caches.
- No shell escape beyond TeX Live's restricted default list, and `latexmk -norc`, so `latexmkrc` files (which are Perl) are ignored.

## Layout

- `crates/texdojo-runner`: the container runner (library) and the `texdojo-spike` binary.
- `examples/hello`: a small LuaLaTeX document for smoke tests.
