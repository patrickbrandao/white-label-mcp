# shellcheck shell=bash
# Uso: . scripts/env.sh
# Coloca no PATH o Rust do rustup e o auxiliar de credenciais do Docker,
# que shells não interativos no macOS não encontram.
for d in /opt/homebrew/opt/rustup/bin "$HOME/.cargo/bin" /Applications/Docker.app/Contents/Resources/bin; do
  if [ -d "$d" ]; then
    case ":$PATH:" in *":$d:"*) ;; *) PATH="$PATH:$d" ;; esac
  fi
done
export PATH
