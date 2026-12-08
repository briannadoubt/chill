# syntax=docker/dockerfile:1.7

ARG RUST_IMAGE=rust:1.95.0-bookworm@sha256:6258907abe69656e41cd992e0b705cdcfabcbbe3db374f92ed2d47121282d4a1
ARG RUNTIME_IMAGE=debian:bookworm-slim@sha256:7b140f374b289a7c2befc338f42ebe6441b7ea838a042bbd5acbfca6ec875818

FROM ${RUST_IMAGE} AS chef

WORKDIR /src/backend

# Install the upstream release binary, verified by digest. Building it with
# `cargo install --locked` compiled cargo-chef's own lockfile, which pins a
# yanked pin-project-lite and printed a warning on every build.
ARG CARGO_CHEF_VERSION=0.1.78
ARG CARGO_CHEF_SHA256_AMD64=aca691abfbfbbe00d482e0ed2249eec3091b65e96a0ce92947fb5b254d48b16d
ARG CARGO_CHEF_SHA256_ARM64=cd59b90fce5fa84c4189648fec33404ec5491791eebdb812df5e7fca8336408d
ARG TARGETARCH
RUN set -eu; \
    case "${TARGETARCH}" in \
      amd64) triple=x86_64-unknown-linux-musl; digest="${CARGO_CHEF_SHA256_AMD64}" ;; \
      arm64) triple=aarch64-unknown-linux-musl; digest="${CARGO_CHEF_SHA256_ARM64}" ;; \
      *) echo "unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    archive="/tmp/cargo-chef-${triple}.tar.xz"; \
    curl --fail --silent --show-error --location --output "${archive}" \
      "https://github.com/LukeMathWalker/cargo-chef/releases/download/v${CARGO_CHEF_VERSION}/cargo-chef-${triple}.tar.xz"; \
    echo "${digest}  ${archive}" | sha256sum --check --strict -; \
    tar -xJf "${archive}" -C /tmp; \
    install -m 0755 "/tmp/cargo-chef-${triple}/cargo-chef" /usr/local/cargo/bin/cargo-chef; \
    rm -rf "${archive}" "/tmp/cargo-chef-${triple}"; \
    cargo chef --version

FROM chef AS planner
COPY sdk/rust/ /src/sdk/rust/
COPY backend/ ./
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build

ARG CHILL_VERSION=dev
ARG CHILL_COMMIT=unknown
ARG CHILL_BUILD_TIME=unknown
ARG CARGO_BUILD_JOBS=1
ENV CHILL_VERSION=${CHILL_VERSION} \
    CHILL_COMMIT=${CHILL_COMMIT} \
    CHILL_BUILD_TIME=${CHILL_BUILD_TIME} \
    CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS} \
    CARGO_PROFILE_RELEASE_LTO=false

COPY --from=planner /src/backend/recipe.json recipe.json
# chill-normalize path-depends on ../../../sdk/rust, which escapes the backend
# workspace root, so cargo-chef cannot reconstruct it from the recipe skeleton.
# The real manifest has to be present before the dependency layer is cooked.
COPY sdk/rust/ /src/sdk/rust/
RUN cargo chef cook --locked --release --recipe-path recipe.json

# The control-plane crate embeds repository-owned policies and migrations at
# compile time, so preserve the repository layout for the source-only layer.
COPY backend/ ./
COPY policies/ /src/policies/
COPY schemas/behavior/v1/envelope.schema.json /src/schemas/behavior/v1/envelope.schema.json

RUN cargo build --locked --release --bin chilld --bin chillctl && \
    install -D -m 0755 target/release/chilld /out/chilld && \
    install -D -m 0755 target/release/chillctl /out/chillctl

FROM ${RUNTIME_IMAGE}

COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build --chown=65532:65532 /out/chilld /usr/local/bin/chilld
COPY --from=build --chown=65532:65532 /out/chillctl /usr/local/bin/chillctl
COPY --from=build --chown=65532:65532 /src/schemas/behavior/v1/envelope.schema.json /usr/local/share/chill/envelope.schema.json
COPY --chown=65532:65532 LICENSE NOTICE /usr/local/share/licenses/chill/

USER 65532:65532
WORKDIR /var/lib/chill
EXPOSE 4318

CMD ["/usr/local/bin/chilld"]
