# TeX dojo compile image: TeX Live plus your fonts, a prebuilt LuaLaTeX font
# cache and your class repos. Built locally by the TeX dojo server (on first
# start and on POST /classes/sync). It may contain commercial fonts, so never
# push it to a public registry.
ARG BASE_IMAGE=texlive/texlive:latest
FROM ${BASE_IMAGE}
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# Fonts go into a system font folder, where luaotfload finds them by family
# name and by file name (including upper-case names like MYRIADPRO-REGULAR.OTF,
# which kpathsea would miss in a texmf tree). Then luaotfload's font names
# database and parsed-font cache are built once into TEXMFSYSVAR, which
# compiles read from.
COPY fonts/ /usr/local/share/fonts/texdojo/
COPY warmup.tex /opt/texdojo/warmup.tex
RUN set -eux; \
    chmod -R a+rX /usr/local/share/fonts/texdojo; \
    fc-cache -f; \
    export TEXMFVAR="$(kpsewhich -var-value TEXMFSYSVAR)"; \
    luaotfload-tool --update --force; \
    cd /tmp; \
    lualatex -interaction=nonstopmode -halt-on-error /opt/texdojo/warmup.tex > /dev/null \
      || { cat /tmp/warmup.log; exit 1; }; \
    rm -f /tmp/warmup.*; \
    chmod -R a+rX "$TEXMFVAR"

# Class repos: every .cls/.sty/... file is copied into TEXMFLOCAL/tex/latex/<repo>.
# CLASSES_REV changes on every sync, so only this layer is rebuilt.
ARG CLASS_REPOS=""
ARG CLASSES_REV=0
RUN set -eux; \
    dest="$(kpsewhich -var-value TEXMFLOCAL)/tex/latex"; \
    for repo in $CLASS_REPOS; do \
      name="$(basename "$repo" .git)"; \
      rm -rf "/tmp/$name" "$dest/$name"; \
      git clone --depth 1 "$repo" "/tmp/$name"; \
      mkdir -p "$dest/$name"; \
      (cd "/tmp/$name" && find . -path ./.git -prune -o -type f \
        \( -name '*.cls' -o -name '*.sty' -o -name '*.clo' -o -name '*.def' \
           -o -name '*.cfg' -o -name '*.bst' -o -name '*.bbx' -o -name '*.cbx' \
           -o -name '*.lbx' -o -name '*.dbx' \) -print0 \
        | xargs -0 -r cp --parents -t "$dest/$name"); \
      git -C "/tmp/$name" log -1 --format="$name %H %cs" >> /opt/texdojo/classes.txt; \
      rm -rf "/tmp/$name"; \
    done; \
    touch /opt/texdojo/classes.txt; \
    mktexlsr
LABEL org.texdojo.classes-rev=$CLASSES_REV
