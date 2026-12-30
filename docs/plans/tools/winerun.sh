#!/bin/bash
# Runs a Windows exe under Wine with a clean environment (a crowded one crashes Wine).
# WINE_HOME: a folder of your own for Wine's files; use one per person or agent.
h="${WINE_HOME:-$HOME/.cache/usagedeck-wine}"
mkdir -p "$h"
exec env -i HOME="$h" PATH=/usr/bin:/bin WINEDEBUG=-all WINEPREFIX="$h/prefix" DISPLAY="$DISPLAY" \
  CARGO_MANIFEST_DIR="$CARGO_MANIFEST_DIR" /usr/lib/wine/wine64 "$@"
