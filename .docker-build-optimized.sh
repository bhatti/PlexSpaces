#!/bin/bash
# Optimized Docker build script with BuildKit cache
# Usage: ./docker-build-optimized.sh [dockerfile] [tag]

set -e

DOCKERFILE="${1:-Dockerfile.firecracker}"
TAG="${2:-plexspaces:firecracker}"

echo "🐳 Building with BuildKit cache optimization..."
echo "   Dockerfile: $DOCKERFILE"
echo "   Tag: $TAG"
echo ""

# Enable BuildKit for cache mounts
export DOCKER_BUILDKIT=1

# Build with cache mount optimization
docker build \
    --progress=plain \
    --file "$DOCKERFILE" \
    --tag "$TAG" \
    --cache-from "$TAG" \
    --build-arg BUILDKIT_INLINE_CACHE=1 \
    .

echo ""
echo "✅ Build complete: $TAG"
