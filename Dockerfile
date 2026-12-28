# Imagens do white-label-mcp (specs/009-imagens-e-distribuicao.md).
#
#   docker build -t white-label-mcp:local .
#   docker build --target full -t white-label-mcp:full .
#
# Cada variante é um alvo. O último é o padrão.
#   full     a mínima, mais Python e Node
#   minimal  Alpine, binário, sh, bash, curl e jq
#
# O binário é copiado por último em cada uma. Assim mudar o código não reinstala
# pacotes. Ele pode ser executado, mas não lido, pelo usuário do container
# (0711): só assim o Linux protege o processo desde o primeiro instante. Com
# permissão de leitura, uma tool lia o token no ambiente do `healthcheck`, antes
# de ele se proteger (specs/006-execucao-de-tools.md, RF-14).

# A versão e o digest mudam juntos. O digest é o do índice, com todas as
# plataformas: docker buildx imagetools inspect alpine:<versão>
ARG ALPINE=alpine:3.25.1@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e

# --- Compilação ---------------------------------------------------------------
# Roda na plataforma da máquina e compila para a de destino, sem emulação.

FROM --platform=$BUILDPLATFORM ${ALPINE} AS toolchain
# gcc e musl-dev ligam só o que roda na compilação (macros e build scripts).
RUN apk add --no-cache gcc musl-dev rustup
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /build
# A versão do Rust vem de rust-toolchain.toml, sem os componentes de
# desenvolvimento. O arquivo não fica em /build para o rustup não instalá-los.
COPY rust-toolchain.toml /tmp/
RUN channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' /tmp/rust-toolchain.toml) \
  && test -n "$channel" \
  && rustup-init -y --no-modify-path --profile minimal --default-toolchain "$channel" \
    --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl

FROM toolchain AS dependencies
ARG TARGETARCH
# O ligador do próprio Rust atende às duas arquiteturas, com binário estático.
ENV RUSTFLAGS="-C linker=rust-lld -C target-feature=+crt-static"
RUN case "$TARGETARCH" in \
    amd64) echo x86_64-unknown-linux-musl ;; \
    arm64) echo aarch64-unknown-linux-musl ;; \
    *) echo "plataforma não atendida: $TARGETARCH" >&2; exit 1 ;; \
  esac > /target-triple
# Compila as dependências com um projeto vazio. Esta camada só é refeita quando
# elas ou a versão do Rust mudam.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
  && echo 'fn main() {}' > src/main.rs \
  && touch src/lib.rs \
  && cargo build --release --locked --target "$(cat /target-triple)"

FROM dependencies AS build
COPY src src
# COPY preserva a data dos arquivos, que pode ser anterior à do projeto vazio.
RUN touch src/main.rs src/lib.rs \
  && cargo build --release --locked --target "$(cat /target-triple)" \
  && cp "target/$(cat /target-triple)/release/white-label-mcp" /white-label-mcp

# --- Execução -----------------------------------------------------------------

FROM ${ALPINE} AS runtime
# A imagem base demora a trazer as correções que o repositório do Alpine já tem;
# por isso o upgrade. Com esta camada em cache, elas só chegam com --no-cache ou
# uma base nova; o CI constrói sempre sem cache.
# O tmpfs montado em /run herda a permissão da pasta, que por padrão é só do root.
RUN apk upgrade --no-cache \
  && apk add --no-cache bash curl jq \
  && addgroup -g 10001 wlm \
  && adduser -D -H -u 10001 -G wlm -s /sbin/nologin wlm \
  && mkdir /data \
  && chmod 1777 /run
LABEL org.opencontainers.image.title="white-label-mcp" \
  org.opencontainers.image.description="Servidor MCP que publica, via HTTP, o conteúdo de uma pasta montada" \
  org.opencontainers.image.source="https://github.com/patrickbrandao/white-label-mcp" \
  org.opencontainers.image.licenses="Apache-2.0"
# Numérico, para que orquestradores confirmem que não é o root.
USER 10001:10001
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --retries=3 --start-period=10s --start-interval=1s \
  CMD ["/usr/local/bin/white-label-mcp", "healthcheck"]
# Forma exec: o binário precisa ser o PID 1 (specs/006-execucao-de-tools.md).
ENTRYPOINT ["/usr/local/bin/white-label-mcp"]

FROM runtime AS runtime-full
# Fixa a versão de cada linguagem, e o Alpine traz as correções dela. Fixar a
# revisão do pacote quebraria a construção a cada correção: o repositório só
# guarda a última. pip e npm ficam de fora: a raiz é somente leitura, e quem
# estende a imagem os instala com `apk add py3-pip npm`.
ARG PYTHON=3.14
ARG NODE=26
USER root
RUN apk add --no-cache "python3~$PYTHON" "nodejs~$NODE"
USER 10001:10001

FROM runtime-full AS full
COPY --from=build --chmod=0711 /white-label-mcp /usr/local/bin/white-label-mcp

FROM runtime AS minimal
COPY --from=build --chmod=0711 /white-label-mcp /usr/local/bin/white-label-mcp
