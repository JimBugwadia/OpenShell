#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Builds the gateway image from this checkout for Docker's architecture and
# loads it into the local Docker image store as openshell/gateway:$IMAGE_TAG.
# The image also carries the Docker and Podman driver binaries.
#
# With cargo-zigbuild, it stages the binaries the way release builds do.
# Otherwise it compiles them in a rust container, which needs no local
# cross-compiler. The gateway links the policy prover's Z3; the container
# build compiles it from source, as release builds do, which needs cmake.
#
# Environment:
#   IMAGE_TAG              image tag (default: dev)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
IMAGE_TAG="${IMAGE_TAG:-dev}"
BINARIES="openshell-gateway openshell-driver-docker openshell-driver-podman"

case "$(docker info --format '{{.Architecture}}')" in
  x86_64 | amd64) ARCH=amd64 ;;
  aarch64 | arm64) ARCH=arm64 ;;
  *) echo "unsupported Docker architecture" >&2; exit 1 ;;
esac
STAGE="${ROOT}/deploy/docker/.build/prebuilt-binaries/${ARCH}"
mkdir -p "${STAGE}"
if command -v cargo-zigbuild >/dev/null 2>&1; then
  PREBUILT_ARCH="${ARCH}" "${ROOT}/tasks/scripts/stage-prebuilt-binaries.sh" gateway
else
  toolchain="$(awk -F'"' '/^channel/ {print $2}' "${ROOT}/rust-toolchain.toml")"
  echo "Building ${BINARIES} for linux/${ARCH} in rust:${toolchain}-trixie..."
  packages="" outputs=""
  for binary in ${BINARIES}; do
    packages="${packages} -p ${binary}"
    outputs="${outputs} /target/release/${binary}"
  done
  docker run --rm -v "${ROOT}:/src" -w /src \
    -v openshell-gateway-image-target:/target -v openshell-gateway-image-cargo:/usr/local/cargo/registry \
    -e CARGO_TARGET_DIR=/target "rust:${toolchain}-trixie" \
    sh -c "apt-get update -qq && apt-get install -y -qq cmake >/dev/null \
      && cargo build -q --locked --release ${packages} --features openshell-gateway/vendored-z3 \
      && install -m 0755 ${outputs} /src/deploy/docker/.build/prebuilt-binaries/${ARCH}/"
fi
cd "${ROOT}"
PREBUILT_AUTO_STAGE=0 IMAGE_TAG="${IMAGE_TAG}" DOCKER_PLATFORM="linux/${ARCH}" \
  tasks/scripts/docker-build-image.sh gateway >/dev/null
echo "Built openshell/gateway:${IMAGE_TAG}"
