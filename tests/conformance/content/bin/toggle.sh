#!/bin/sh
# Uso: toggle.sh <pasta> <arquivo>
# Publica o arquivo ou o esconde com um ponto no nome. `mv` é atômico, e o
# servidor nunca vê um arquivo pela metade.
set -eu
if [ -e "$1/$2" ]; then
  mv "$1/$2" "$1/.$2"
  echo hidden
else
  mv "$1/.$2" "$1/$2"
  echo published
fi
