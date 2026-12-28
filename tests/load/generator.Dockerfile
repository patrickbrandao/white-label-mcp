
# --- Gerador de carga ------------------------------------------------------------
# Não é um Dockerfile completo: run.sh o acrescenta ao da raiz, para compilar com
# o mesmo Rust, fixado lá. `load` é a pasta tests/load.

FROM toolchain AS generator-build
COPY --from=load generator.rs endurance.rs /build/
RUN rustc --edition 2024 -C opt-level=3 -C linker=rust-lld -C target-feature=+crt-static \
  -C panic=abort -D warnings --target "$(uname -m)-unknown-linux-musl" -o /generator generator.rs

FROM scratch AS generator
COPY --from=generator-build /generator /generator
ENTRYPOINT ["/generator"]
