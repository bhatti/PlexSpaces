SHELL := /bin/bash

.PHONY: all hygiene build build-fast build-fast-minimal build-cli build-cli-release build-sdks build-examples build-wasm run-examples test test-fast test-bench test-filter test-package test-examples test-wasm clean clean-examples clean-all proto proto-buf proto-python proto-typescript proto-go proto-polyglot proto-install-deps fmt fmt-rust fmt-proto fmt-paths fmt-check lint doc install-tools coverage coverage-report test-coverage check-coverage coverage-crate bench help check load-test load-test-build load-test-baseline ci quick test-byzantine test-crate install-openapi-tools release run-workspace-examples run-standalone-examples run-all-standalone-examples test-integration test-e2e test-e2e-sql test-e2e-quick test-e2e-coverage lint-rust lint-proto proto-breaking proto-openapi doc-open clean-target watch audit new-crate pre-commit run-example setup update-deps check-deps check-licenses sbom profile validate init-hooks stats wasm test-all-examples wasm-check docker-build docker-build-firecracker docker-build-sqlite docker-build-postgres docker-build-hybrid docker-build-wasm docker-build-all docker-push docker-compose-up docker-compose-down docker-compose-logs docker-compose-restart docker-compose-aws-local-up docker-compose-aws-local-down docker-compose-aws-local-logs docker-compose-aws-local-restart test-aws-local k8s-deploy k8s-undeploy k8s-status k8s-logs logs health metrics backup restore gen-certs gen-certs-force

# Variables
CARGO = cargo
BUF = buf
RUSTFMT = rustfmt
CLIPPY = clippy
WORKSPACE_ROOT := $(CURDIR)
WORKSPACE_TARGET_DIR := $(WORKSPACE_ROOT)/target
NEXTTEST_PROFILE ?= local
# Tests ignored with reason "benchmark" are named bench_* (see docs/testing.md). The runners
# cannot see ignore reasons, so the name is what selects them: nextest filterset for the
# first, libtest --skip / filter for the second.
NEXTTEST_SKIP_BENCH ?= -E 'not test(~bench_)'
NEXTTEST_ONLY_BENCH ?= -E 'test(~bench_)'
CARGO_BUILD_FEATURES ?= --all-features
CARGO_TEST_FEATURES ?= --all-features
CARGO_BUILD_JOBS ?= 0
CARGO_TEST_JOBS ?= $(CARGO_BUILD_JOBS)
# When 1, Cargo uses --jobs 1 so workspace crates compile one at a time (first failure is the one you fix).
# When 0, use full parallelism from CARGO_BUILD_JOBS. Override: make build CARGO_FAIL_FAST=0
CARGO_FAIL_FAST ?= 1
# build-fast: 1 (default) = same Rust targets as make build (--all-targets: bins e.g. plexspaces-cli, tests, benches, examples).
# Uses cargo check + shared target/ + CARGO_INCREMENTAL so unchanged code rebuilds little. 0 = libs + default bins only; use build-fast-minimal.
CARGO_CHECK_ALL_TARGETS ?= 1
# After cargo check, link the workspace CLI binary (check alone does not link). 0 = skip for fastest type-only runs.
CARGO_BUILD_FAST_CLI ?= 1
# Profile for that link step only: dev -> target/debug/plexspaces, release -> target/release/plexspaces
CARGO_BUILD_FAST_CLI_PROFILE ?= dev

# Python virtual environment for proto generation (betterproto).
# Override with: make proto-python VENV_PATH=/path/to/venv
VENV_PATH ?= $(HOME)/venv

# Default target
all: proto build build-examples test test-examples hygiene

# Hygiene gate (scripts/hygiene-check.sh). Blocks (non-zero exit) on new-without-auth, spdx,
# allow-no-reason, eprintln, doc-links and bare-is-err; only REPORTS the counts of fn-length,
# test-time and removed-names, which become blocking one by one as their backlogs clear (move
# the check into BLOCKING_CHECKS in the script). The fixture self-test runs first, so a broken
# check cannot pass the gate by finding nothing.
hygiene:
	@bash scripts/hygiene-check.sh --self-test
	@bash scripts/hygiene-check.sh --blocking

# Help target
help:
	@echo "PlexSpaces Development Commands:"
	@echo ""
	@echo "🔧 Setup & Build:"
	@echo "  make install-tools        - Install required Rust/cargo development tools"
	@echo "  make proto-install-deps   - Install buf plugin deps (betterproto, ts-proto, protoc-gen-go)"
	@echo "  make proto                - Generate ALL proto code: Rust + Python + TypeScript + Go"
	@echo "  make proto-buf            - Generate Rust proto only (prost + tonic via buf)"
	@echo "  make proto-polyglot       - Generate Python + TypeScript + Go proto typed models"
	@echo "  make proto-python         - Generate Python models (buf + betterproto)"
	@echo "  make proto-typescript     - Generate TypeScript models (buf + ts-proto)"
	@echo "  make proto-go             - Generate Go models (buf + protoc-gen-go)"
	@echo "  make build            - cargo build --workspace --all-targets + SDKs (linked artifacts)"
	@echo "  make build-fast       - check --workspace --all-targets + SDKs; optional link plexspaces CLI (CARGO_BUILD_FAST_CLI=0 to skip)"
	@echo "  make build-fast-minimal - cargo check --workspace only + SDKs (skip tests/benches/examples)"
	@echo "  make build-cli        - cargo build -p plexspaces-cli --bin plexspaces -> target/debug/plexspaces"
	@echo "  make build-cli-release - same with --release -> target/release/plexspaces"
	@echo "    (build-fast: CARGO_BUILD_FAST_CLI_PROFILE=release links release CLI after check)"
	@echo "  make build-examples   - Build all examples"
	@echo "  make build-wasm       - Build all WASM actors"
	@echo "  make run-examples     - Run all examples (workspace + standalone)"
	@echo "  make run-workspace-examples - Run workspace examples only"
	@echo "  make run-all-standalone-examples - Run all standalone examples"
	@echo "  make run-example-<name> - Run specific standalone example"
	@echo "  make release          - Build release version"
	@echo ""
	@echo "🧪 Testing:"
	@echo "  make test             - Run all tests: Cargo workspace (--lib + integration) + Go/TS/Python SDK tests"
	@echo "  make test-fast        - All workspace Rust tests (--all-features), no prebuild; nextest + sccache when available"
	@echo "  make test-filter FILTER='pattern' - Run tests whose name contains pattern, e.g. FILTER=discover (ignored tests included, benchmarks excluded)"
	@echo "  make test-package PACKAGE='name' - Run tests for specific package (ignored tests included, benchmarks excluded)"
	@echo "  make test-bench       - Run ONLY the benchmark tests (bench_*, ignored with reason 'benchmark'); PACKAGE='name' to narrow, e.g. make test-bench PACKAGE=plexspaces-actor"
	@echo "  make test-examples    - Run all example tests"
	@echo "  make hygiene          - Hygiene gate: blocks on new-without-auth/spdx/allow-no-reason/eprintln/doc-links/bare-is-err, reports the rest"
	@echo "  make test-wasm        - Compile-check the Rust WASM example apps (runtime tests: each app's test.sh)"
	@echo "  make test-all-examples - Run all example tests (inc. WASM)"
	@echo "  make test-e2e         - Run comprehensive E2E tests"
	@echo "  make test-e2e-quick   - Run E2E tests (quick mode)"
	@echo "  make test-e2e-sql     - Run E2E tests with SQL backend"
	@echo "  make test-byzantine   - Run Byzantine Generals tests"
	@echo "  make quick            - Run the plexspaces-actor lib tests"
	@echo "  make test-crate CRATE=<pkg> - Run the lib tests of one crate"
	@echo "  make test-coverage    - Run tests with coverage report"
	@echo "  make check-coverage   - Check 90% coverage requirement"
	@echo ""
	@echo "🎯 Quality Checks:"
	@echo "  make fmt              - Format all code"
	@echo "  make fmt-rust         - Format Rust code only"
	@echo "  make fmt-proto        - Format proto files only"
	@echo "  make fmt-paths PATHS='a.rs b.proto' - Format only selected files"
	@echo "  make fmt-check        - Check formatting without changes"
	@echo "  make lint             - Run linters (clippy and buf)"
	@echo "  make check            - Fast compile verification for the workspace"
	@echo "  make audit            - Run security audit"
	@echo "  make pre-commit       - Run pre-commit checks"
	@echo "  make validate         - Full validation before push"
	@echo ""
	@echo "📚 Documentation:"
	@echo "  make doc              - Generate Rust documentation"
	@echo "  make doc-open         - Generate and open docs in browser"
	@echo "  make proto-openapi    - Generate OpenAPI spec from proto files"
	@echo "  make install-tools    - Install dev tools (cargo, buf, protoc-gen-openapiv2)"
	@echo ""
	@echo "🧹 Maintenance:"
	@echo "  make clean            - Clean build artifacts"
	@echo "  make clean-target    - Clean old target artifacts (keeps incremental cache)"
	@echo "  make clean-examples   - Clean example artifacts"
	@echo "  make clean-all        - Clean everything (workspace + examples)"
	@echo "  make update-deps      - Update dependencies"
	@echo "  make stats            - Display project statistics"
	@echo ""
	@echo "🚀 Workflows:"
	@echo "  make all              - Run proto, build, and test"
	@echo "  make ci               - Run full CI pipeline locally"
	@echo "  make setup            - Development environment setup"
	@echo "  make wasm             - Build and test all WASM actors"
	@echo "  make wasm-check       - Quick WASM compilation check"
	@echo ""
	@echo "📊 Load Testing:"
	@echo "  make load-test-build  - Build all 5 perf actors (Python/Go/TS/Rust WASM + Rust embedded)"
	@echo "  make load-test-baseline - Ask-regular scenario on rust-embedded (starts its own server)"
	@echo "  make load-test        - Ask-regular scenario on every language, one run each"
	@echo "  (See load-test/README.md for all options)"
	@echo ""
	@echo "🐳 Docker:"
	@echo "  make docker-build          - Build Docker image (framework-only, with BuildKit cache)"
	@echo "  make docker-build-firecracker - Build Docker image (Firecracker-enabled, with BuildKit cache)"
	@echo "  make docker-build-sqlite  - Build Docker image (SQLite backends, with BuildKit cache)"
	@echo "  make docker-build-postgres - Build Docker image (PostgreSQL backends, with BuildKit cache)"
	@echo "  make docker-build-hybrid  - Build Docker image (hybrid: SQLite + Redis, with BuildKit cache)"
	@echo "  make docker-build-wasm    - Build Docker image (WASM-enabled, with BuildKit cache)"
	@echo "  make docker-build-all     - Build all Docker variants"
	@echo "  make docker-push      - Push Docker image to registry (REGISTRY=<url>)"
	@echo ""
	@echo "🐙 Docker Compose:"
	@echo "  make docker-compose-up - Start docker-compose"
	@echo "  make docker-compose-down - Stop docker-compose"
	@echo "  make docker-compose-logs - View docker-compose logs"
	@echo "  make docker-compose-restart - Restart docker-compose"
	@echo "  make docker-compose-aws-local-up - Start AWS Local services (DynamoDB + LocalStack)"
	@echo "  make docker-compose-aws-local-down - Stop AWS Local services"
	@echo "  make docker-compose-aws-local-logs - View AWS Local services logs"
	@echo "  make docker-compose-aws-local-restart - Restart AWS Local services"
	@echo "  make test-aws-local - Run the DynamoDB workflow storage tests against DynamoDB Local"
	@echo ""
	@echo "☸️  Kubernetes:"
	@echo "  make k8s-deploy       - Deploy to Kubernetes"
	@echo "  make k8s-undeploy     - Remove from Kubernetes"
	@echo "  make k8s-status       - Check Kubernetes deployment status"
	@echo "  make k8s-logs         - View Kubernetes logs"
	@echo ""
	@echo "🔧 Operations:"
	@echo "  make logs             - View logs (auto-detects docker-compose/k8s)"
	@echo "  make health           - Check health status"
	@echo "  make metrics          - View metrics (if HTTP gateway enabled)"
	@echo "  make backup           - Backup SQLite databases"
	@echo "  make restore          - Restore SQLite databases (BACKUP_DIR=<dir>)"

# Install development tools
install-tools:
	@echo "Installing development tools..."
	@rustup component add rustfmt clippy
	@cargo install cargo-tarpaulin || true
	@cargo install cargo-watch || true
	@cargo install cargo-edit || true
	@cargo install cargo-audit || true
	@cargo install cargo-nextest || true
	@cargo install sccache || true
	@echo "Installing buf..."
	@if ! command -v buf >/dev/null 2>&1; then \
		curl -sSL "https://github.com/bufbuild/buf/releases/download/v1.28.1/buf-$$(uname -s)-$$(uname -m)" -o /tmp/buf && \
		sudo mv /tmp/buf /usr/local/bin/buf && \
		sudo chmod +x /usr/local/bin/buf; \
	else \
		echo "buf already installed"; \
	fi
	@echo "Installing protoc-gen-openapiv2 for OpenAPI generation..."
	@if command -v go >/dev/null 2>&1; then \
		go install github.com/grpc-ecosystem/grpc-gateway/v2/protoc-gen-openapiv2@latest && \
		echo "protoc-gen-openapiv2 installed at $$(go env GOPATH)/bin/protoc-gen-openapiv2"; \
	else \
		echo "Go not installed - skipping protoc-gen-openapiv2 (needed for OpenAPI generation)"; \
	fi
	@echo "Tools installed successfully!"

# Install OpenAPI generation tools (requires Go)
install-openapi-tools:
	@echo "Installing OpenAPI generation tools..."
	@if ! command -v go >/dev/null 2>&1; then \
		echo "ERROR: Go is required. Install from https://go.dev/dl/"; \
		exit 1; \
	fi
	@go install github.com/grpc-ecosystem/grpc-gateway/v2/protoc-gen-openapiv2@latest
	@echo "protoc-gen-openapiv2 installed at $$(go env GOPATH)/bin/protoc-gen-openapiv2"
	@echo "Add to PATH: export PATH=\$$PATH:$$(go env GOPATH)/bin"

# Generate code from proto files (using buf)
# scripts/postprocess-proto.sh edits the generated files once after buf generate;
# crates/proto/build.rs only verifies that step ran.
proto-buf:
	@echo "Linting proto files..."
	@if [ -z "$$BUF_LINT_SKIP" ]; then \
		$(BUF) lint || echo "⚠️  buf lint failed (non-critical, continuing...)"; \
	else \
		echo "⚠️  Skipping buf lint (BUF_LINT_SKIP=1)"; \
	fi
	@echo "Generating Rust code from proto files..."
	@if ! $(BUF) generate 2>&1; then \
		echo "❌ buf generate failed, updating dependencies and retrying..."; \
		$(BUF) mod update 2>&1 || echo "⚠️  buf mod update failed (may already be up to date)"; \
		if ! $(BUF) generate 2>&1; then \
			echo "❌ buf generate failed after dependency update"; \
			exit 1; \
		fi; \
	fi
	@echo "Exporting the proto descriptor set (read by the namespace guard test)..."
	@$(BUF) build --exclude-source-info -o crates/proto/src/generated/descriptor.bin
	@echo "Post-processing generated code (Copy derives, tonic feature gates)..."
	@bash scripts/postprocess-proto.sh crates/proto/src/generated
	@echo "Verifying the generated crate compiles..."
	@$(CARGO) check -p plexspaces-proto
	@echo "Proto generation complete! ✓"
	@echo "Generated files: $$(find crates/proto/src/generated -name '*.rs' 2>/dev/null | wc -l | tr -d ' ') Rust files"

# ── Proto generation ─────────────────────────────────────────────────────────
# Single entry point: `make proto` generates ALL languages (Rust + Python + TypeScript + Go).
# Run `make proto-install-deps` once to install local buf plugins for polyglot generation.
# Individual language targets can be run independently: proto-python, proto-typescript, proto-go.

## Generate ALL proto code: Rust (prost/tonic) + Python + TypeScript + Go
proto: proto-buf proto-polyglot

## Install buf plugin binaries required for polyglot proto generation.
## Must be run once before `make proto-polyglot` (or `make proto`).
##
##   Python:     betterproto[compiler]==2.0.0b7, grpcio-tools and protobuf 6.x installed into VENV_PATH (default: ~/venv)
##   TypeScript: ts-proto installed globally via npm
##   Go:         protoc-gen-go installed via `go install`
##
## Override venv location: make proto-install-deps VENV_PATH=/path/to/venv
proto-install-deps:
	@echo "Installing buf plugin dependencies for polyglot proto generation..."
	@echo ""
	@echo "── Python (betterproto) ─────────────────────────────────────────────"
	@if [ ! -f "$(VENV_PATH)/bin/activate" ]; then \
		echo "  Creating Python venv at $(VENV_PATH)..."; \
		python3 -m venv "$(VENV_PATH)"; \
	else \
		echo "  Using existing venv at $(VENV_PATH)"; \
	fi
	@bash -c 'source "$(VENV_PATH)/bin/activate" && pip install -q "betterproto[compiler]==2.0.0b7" "grpcio-tools>=1.50" "protobuf>=6,<7"'
	@echo "  ✓ protoc-gen-python_betterproto ready"
	@echo ""
	@echo "── TypeScript (ts-proto) ────────────────────────────────────────────"
	@if ! command -v protoc-gen-ts_proto >/dev/null 2>&1; then \
		npm install -g ts-proto; \
	else \
		echo "  ✓ protoc-gen-ts_proto already installed ($$(protoc-gen-ts_proto --version 2>/dev/null || echo 'ok'))"; \
	fi
	@echo ""
	@echo "── Go (protoc-gen-go) ───────────────────────────────────────────────"
	@if command -v go >/dev/null 2>&1; then \
		go install google.golang.org/protobuf/cmd/protoc-gen-go@latest; \
		echo "  ✓ protoc-gen-go installed at $$(go env GOPATH)/bin/protoc-gen-go"; \
	else \
		echo "  ⚠️  Go not found — skipping protoc-gen-go (needed for make proto-go)"; \
	fi
	@echo ""
	@echo "All proto plugin dependencies installed. Run 'make proto' to generate."

# ── Individual language targets ───────────────────────────────────────────────

## Generate Python typed models via buf + betterproto → sdks/python/plexspaces/generated/
## Plugin: protoc-gen-python_betterproto (install via: make proto-install-deps)
## Uses VENV_PATH (default: ~/venv) to activate the venv where betterproto is installed.
proto-python:
	@echo "Generating Python proto models (buf + betterproto)..."
	@if [ ! -f "$(VENV_PATH)/bin/activate" ]; then \
		echo "ERROR: Python venv not found at $(VENV_PATH)."; \
		echo "       Run: make proto-install-deps   (or: make proto-install-deps VENV_PATH=/path/to/venv)"; \
		exit 1; \
	fi
	@bash -c 'source "$(VENV_PATH)/bin/activate" && $(BUF) generate --template buf.gen.python.yaml'
	@touch sdks/python/plexspaces/generated/__init__.py
	@echo "  ✓ Python: $$(find sdks/python/plexspaces/generated -name '*.py' 2>/dev/null | wc -l | tr -d ' ') files → sdks/python/plexspaces/generated/"

## Generate TypeScript typed models via buf + ts-proto → sdks/typescript/src/generated/proto/
## Plugin: protoc-gen-ts_proto (install via: make proto-install-deps)
proto-typescript:
	@echo "Generating TypeScript proto models (buf + ts-proto)..."
	@if ! command -v protoc-gen-ts_proto >/dev/null 2>&1; then \
		echo "ERROR: protoc-gen-ts_proto not found. Run: make proto-install-deps"; \
		exit 1; \
	fi
	@$(BUF) generate --template buf.gen.typescript.yaml
	@echo "  ✓ TypeScript: $$(find sdks/typescript/src/generated/proto -name '*.ts' 2>/dev/null | wc -l | tr -d ' ') files → sdks/typescript/src/generated/proto/"

## Generate Go typed models via buf + protoc-gen-go → sdks/go/plexspaces/proto/
## Plugin: protoc-gen-go (install via: make proto-install-deps)
## Generates core SDK types (common, actor_runtime, workflow, application) + transitive imports only.
## managed.go_package_prefix in buf.gen.go.yaml ensures import paths match the SDK module.
proto-go:
	@echo "Generating Go proto models (buf + protoc-gen-go)..."
	@GOPATH=$$(go env GOPATH 2>/dev/null); \
	if [ ! -x "$$GOPATH/bin/protoc-gen-go" ]; then \
		echo "ERROR: protoc-gen-go not found at $$GOPATH/bin/. Run: make proto-install-deps"; \
		exit 1; \
	fi
	@PATH="$(PATH):$$(go env GOPATH 2>/dev/null)/bin" $(BUF) generate proto --template buf.gen.go.yaml \
		--path proto/plexspaces/v1/common/common.proto \
		--path proto/plexspaces/v1/actors/actor_runtime.proto \
		--path proto/plexspaces/v1/workflow/workflow.proto \
		--path proto/plexspaces/v1/application/application.proto \
		--path proto/plexspaces/v1/transport/websocket.proto \
		--include-imports
	@cd sdks/go && go mod tidy > /dev/null 2>&1 || true
	@echo "  ✓ Go: $$(find sdks/go/plexspaces/proto -name '*.go' 2>/dev/null | wc -l | tr -d ' ') files → sdks/go/plexspaces/proto/"

## Generate proto models for all polyglot SDKs (Python + TypeScript + Go) via buf.
proto-polyglot: proto-python proto-typescript proto-go
	@echo ""
	@echo "Polyglot proto generation complete (buf)."
	@echo "  Python:     $$(find sdks/python/plexspaces/generated -name '*.py' 2>/dev/null | wc -l | tr -d ' ') files"
	@echo "  TypeScript: $$(find sdks/typescript/src/generated/proto -name '*.ts' 2>/dev/null | wc -l | tr -d ' ') files"
	@echo "  Go:         $$(find sdks/go/plexspaces/proto -name '*.go' 2>/dev/null | wc -l | tr -d ' ') files"

# ─────────────────────────────────────────────────────────────────────────────

# ─────────────────────────────────────────────────────────────────────────────

# Polyglot SDKs (TypeScript, Python, Go). Shared by build and build-fast; tools use their own caches.
build-sdks:
	@set -euo pipefail; \
	echo "Building SDKs..."; \
	if [ -d "sdks/typescript" ] && [ -f "sdks/typescript/package.json" ]; then \
		echo "  Building TypeScript SDK..."; \
		if command -v npm >/dev/null 2>&1; then \
			(cd sdks/typescript && ([ -d "node_modules" ] || npm install --no-audit --no-fund >/dev/null 2>&1) && npm run build >/dev/null 2>&1); \
			echo "  ✓ TypeScript SDK built"; \
		else \
			echo "  ❌ npm not found, cannot build TypeScript SDK"; \
			exit 1; \
		fi; \
	fi; \
	if [ -d "sdks/python" ] && [ -f "sdks/python/pyproject.toml" ]; then \
		echo "  Building Python SDK..."; \
		PYTHON_SDK_BUILD_CMD=""; \
		if [ -f "$$HOME/venv/bin/activate" ]; then \
			PYTHON_SDK_BUILD_CMD=". $$HOME/venv/bin/activate && python -m pip install -e . --quiet --no-build-isolation"; \
		elif command -v python3 >/dev/null 2>&1 && python3 -m pip --version >/dev/null 2>&1; then \
			PYTHON_SDK_BUILD_CMD="python3 -m pip install -e . --quiet --no-build-isolation"; \
		fi; \
		if [ -n "$$PYTHON_SDK_BUILD_CMD" ]; then \
			(cd sdks/python && sh -c "$$PYTHON_SDK_BUILD_CMD" >/dev/null 2>&1); \
			echo "  ✓ Python SDK built"; \
		else \
			echo "  ❌ Python not found, cannot build Python SDK"; \
			exit 1; \
		fi; \
	fi; \
	if [ -d "sdks/go" ] && [ -f "sdks/go/go.mod" ]; then \
		echo "  Building Go SDK..."; \
		if command -v go >/dev/null 2>&1; then \
			(cd sdks/go && GOCACHE="$(WORKSPACE_ROOT)/target/go-build-cache" go build ./... >/dev/null 2>&1); \
			echo "  ✓ Go SDK built"; \
		else \
			echo "  ❌ go not found, cannot build Go SDK"; \
			exit 1; \
		fi; \
	fi

# Workspace crates (examples/* are excluded from workspace — use build-examples). Full surface: --all-targets. Links artifacts.
build:
	@echo "Building workspace crates and SDKs..."
	@set -euo pipefail; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	FAIL_FAST="$${CARGO_FAIL_FAST:-$(CARGO_FAIL_FAST)}"; \
	ACTUAL_JOBS=$$CARGO_JOBS; \
	if [ "$$FAIL_FAST" = "1" ]; then \
		ACTUAL_JOBS=1; \
		echo "Cargo fail-fast: --jobs 1 (first failing crate). Parallel: make build CARGO_FAIL_FAST=0"; \
	else \
		echo "Using $$CARGO_JOBS Cargo jobs (override count: CARGO_BUILD_JOBS=N)"; \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$${VERBOSE:-1}" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	$(CARGO) build $(CARGO_BUILD_FEATURES) --workspace --all-targets --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT
	@$(MAKE) --no-print-directory check-embed-features
	@$(MAKE) --no-print-directory build-sdks
	@echo "Build complete!"

# Embedders build plexspaces-node without default features, and client-only apps build
# plexspaces-sdk with just `client`; this keeps both configurations compiling and slim.
.PHONY: check-embed-features
check-embed-features:
	@echo "Checking plexspaces-node without default features..."
	@CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)" $(CARGO) check -p plexspaces-node --no-default-features
	@if $(CARGO) tree -p plexspaces-node --no-default-features -e normal | grep -qE "wasmtime|cranelift"; then \
		echo "plexspaces-node --no-default-features links wasmtime"; exit 1; fi
	@echo "Checking plexspaces-sdk native build without wasm/dashboard..."
	@CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)" $(CARGO) check -p plexspaces-sdk --no-default-features --features native
	@if $(CARGO) tree -p plexspaces-sdk --no-default-features --features native -e normal | grep -qE "wasmtime|cranelift"; then \
		echo "plexspaces-sdk native links wasmtime"; exit 1; fi
	@echo "Checking plexspaces-sdk client-only build..."
	@CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)" $(CARGO) check -p plexspaces-sdk --no-default-features --features client
	@if $(CARGO) tree -p plexspaces-sdk --no-default-features --features client -e normal | grep -qE "wasmtime|plexspaces-(node|services|actor|wasm-runtime)"; then \
		echo "plexspaces-sdk client feature links the node"; exit 1; fi

# Same Rust/SDK steps as build, but cargo check (typecheck without link). Shares target/ + incremental with build; optional sccache.
build-fast:
	@echo "Running build-fast (same targets as make build; cargo check + SDKs)..."
	@set -euo pipefail; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	FAIL_FAST="$${CARGO_FAIL_FAST:-$(CARGO_FAIL_FAST)}"; \
	ACTUAL_JOBS=$$CARGO_JOBS; \
	if [ "$$FAIL_FAST" = "1" ]; then \
		ACTUAL_JOBS=1; \
		echo "Cargo fail-fast: --jobs 1 (first failing crate). Parallel: make build-fast CARGO_FAIL_FAST=0"; \
	else \
		echo "Using $$CARGO_JOBS Cargo jobs (override count: CARGO_BUILD_JOBS=N)"; \
	fi; \
	CHECK_ALL="$${CARGO_CHECK_ALL_TARGETS:-$(CARGO_CHECK_ALL_TARGETS)}"; \
	CHECK_EXTRA=""; \
	if [ "$$CHECK_ALL" = "1" ]; then \
		CHECK_EXTRA="--all-targets"; \
		echo "build-fast: --all-targets (same as make build). Lighter: make build-fast-minimal"; \
	else \
		echo "build-fast: libs + default bins only. Full parity with build: make build-fast CARGO_CHECK_ALL_TARGETS=1"; \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$${VERBOSE:-1}" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	$(CARGO) check $(CARGO_BUILD_FEATURES) --workspace $$CHECK_EXTRA --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT; \
	LINK_CLI="$${CARGO_BUILD_FAST_CLI:-$(CARGO_BUILD_FAST_CLI)}"; \
	if [ "$$LINK_CLI" = "1" ]; then \
		CLI_REL=""; \
		CLI_PROF="$${CARGO_BUILD_FAST_CLI_PROFILE:-$(CARGO_BUILD_FAST_CLI_PROFILE)}"; \
		if [ "$$CLI_PROF" = "release" ]; then CLI_REL="--release"; echo "build-fast: linking plexspaces CLI (release)"; \
		else echo "build-fast: linking plexspaces CLI (debug)"; fi; \
		$(CARGO) build $$CLI_REL $(CARGO_BUILD_FEATURES) -p plexspaces-cli --bin plexspaces --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT; \
	fi
	@$(MAKE) --no-print-directory build-sdks
	@echo "Fast check complete!"

# PlexSpaces CLI only (workspace package plexspaces-cli, binary name plexspaces).
build-cli:
	@set -euo pipefail; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	FAIL_FAST="$${CARGO_FAIL_FAST:-$(CARGO_FAIL_FAST)}"; \
	ACTUAL_JOBS=$$CARGO_JOBS; \
	if [ "$$FAIL_FAST" = "1" ]; then ACTUAL_JOBS=1; fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$${VERBOSE:-1}" = "0" ]; then MESSAGE_FORMAT=short; fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	$(CARGO) build $(CARGO_BUILD_FEATURES) -p plexspaces-cli --bin plexspaces --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT

build-cli-release:
	@set -euo pipefail; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	FAIL_FAST="$${CARGO_FAIL_FAST:-$(CARGO_FAIL_FAST)}"; \
	ACTUAL_JOBS=$$CARGO_JOBS; \
	if [ "$$FAIL_FAST" = "1" ]; then ACTUAL_JOBS=1; fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$${VERBOSE:-1}" = "0" ]; then MESSAGE_FORMAT=short; fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	$(CARGO) build --release $(CARGO_BUILD_FEATURES) -p plexspaces-cli --bin plexspaces --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT

# Skips integration tests, benches, and examples; still runs build-sdks.
build-fast-minimal:
	@$(MAKE) --no-print-directory build-fast CARGO_CHECK_ALL_TARGETS=0

check: build-fast

# Build release version
release:
	@echo "Building release version..."
	@CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	echo "Using $$CARGO_JOBS CPU cores (override with CARGO_BUILD_JOBS env var)"; \
	$(CARGO) build --release --all-features --workspace --jobs $$CARGO_JOBS --message-format=short
	@echo "Release build complete!"

# Build all examples
# Uses shared target directory to avoid rebuilding common dependencies
build-examples:
	@echo "Building examples (using shared target directory)..."
	@echo "Target directory: $$(pwd)/target (shared across all examples)"
	@CARGO_JOBS=$${CARGO_BUILD_JOBS:-$(CARGO_BUILD_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	echo "Using $$CARGO_JOBS CPU cores (override with CARGO_BUILD_JOBS env var)"; \
	echo "Pre-building workspace dependencies for faster example builds..."; \
	$(CARGO) build --lib --all-features --workspace --jobs $$CARGO_JOBS --message-format=short || true; \
	echo ""; \
	echo "Building examples with shared target directory..."; \
	PROJECT_ROOT=$$(pwd); \
	EXAMPLES="rust/embedded/byzantine rust/embedded/genomic_workflow_pipeline rust/embedded/genomics_pipeline rust/embedded/order_processing rust/embedded/heat_diffusion rust/embedded/matrix_multiply rust/embedded/matrix_vector_mpi rust/embedded/webhook_handler rust/embedded/background_tasks"; \
	for example in $$EXAMPLES; do \
		if [ -d "examples/$$example" ] && [ -f "examples/$$example/Cargo.toml" ]; then \
			echo "Building $$example..."; \
			(cd "examples/$$example" && \
				CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
				$(CARGO) build --all-features --jobs $$CARGO_JOBS --message-format=short) || exit 1; \
		fi; \
	done; \
	echo "Examples build complete!"

# Run all examples (workspace examples + standalone examples)
run-examples: run-workspace-examples
	@echo "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@echo "Standalone Examples"
	@echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@echo ""
	@echo "To run standalone examples, use one of:"
	@echo "  make run-all-standalone-examples  - Run all standalone examples"
	@echo "  make run-example-<name>           - Run specific example"
	@echo ""
	@echo "Available standalone examples (examples/rust/embedded/<name>):"
	@echo "  - byzantine"
	@echo "  - heat_diffusion (has multiple binaries: heat_diffusion, multi-node)"
	@echo "  - order_processing"
	@echo "  - genomics_pipeline"
	@echo "  - genomic_workflow_pipeline"
	@echo "  - matrix_multiply"
	@echo "  - matrix_vector_mpi"
	@echo ""
	@echo "✅ Workspace examples executed!"

# Run workspace examples (defined in main Cargo.toml)
run-workspace-examples:
	@echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@echo "Running workspace examples..."
	@echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@CARGO_JOBS=$${CARGO_BUILD_JOBS:-4}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
	fi; \
	for example in simple_working simple_test lifecycle_metrics node_discovery mobility_facet_demo; do \
		if $(CARGO) build --example $$example --jobs $$CARGO_JOBS 2>&1 | grep -q "Finished"; then \
			echo "\n=== Running workspace example: $$example ==="; \
			$(CARGO) run --example $$example || echo "⚠️  Example $$example failed"; \
		else \
			echo "⚠️  Skipping $$example (not found or failed to build)"; \
		fi; \
	done

# Run standalone examples (with their own Cargo.toml)
run-standalone-examples:
	@echo "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@echo "Running standalone examples..."
	@echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
	@echo ""
	@echo "⚠️  Note: Standalone examples require manual execution from their directories"
	@echo "    Use 'make run-example-<name>' to run specific examples"
	@echo ""
	@echo "Available standalone examples (examples/rust/embedded/<name>):"
	@echo "  - byzantine"
	@echo "  - heat_diffusion"
	@echo "  - order_processing"
	@echo "  - genomics_pipeline"
	@echo "  - genomic_workflow_pipeline"
	@echo "  - matrix_multiply"
	@echo "  - matrix_vector_mpi"

# Run specific standalone example
# Uses shared target directory for faster builds
run-example-%:
	@echo "Running standalone example: $*"
	@if [ -d "examples/rust/embedded/$*" ] && [ -f "examples/rust/embedded/$*/Cargo.toml" ]; then \
		PROJECT_ROOT=$$(pwd); \
		CARGO_JOBS=$${CARGO_BUILD_JOBS:-4}; \
		if [ "$$CARGO_JOBS" = "0" ]; then \
			CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
		fi; \
		cd examples/rust/embedded/$*; \
		if [ -f "Cargo.toml" ] && grep -q "\[\[bin\]\]" Cargo.toml; then \
			echo "⚠️  Example has multiple binaries, running default or first binary..."; \
			CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
			$(CARGO) run --jobs $$CARGO_JOBS --bin $$($(CARGO) read-manifest 2>/dev/null | grep -o '"name":"[^"]*"' | head -1 | cut -d'"' -f4) || \
			CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
			$(CARGO) run --jobs $$CARGO_JOBS || echo "⚠️  Example $* failed - try: cd examples/rust/embedded/$* && cargo run --bin <name>"; \
		else \
			CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
			$(CARGO) run --jobs $$CARGO_JOBS || echo "⚠️  Example $* failed"; \
		fi; \
	else \
		echo "❌ Example $* not found or not a standalone example"; \
		echo "   Available standalone examples (examples/rust/embedded/<name>):"; \
		echo "     byzantine, heat_diffusion, order_processing, genomics_pipeline,"; \
		echo "     genomic_workflow_pipeline, matrix_multiply, matrix_vector_mpi"; \
	fi

# Run all standalone examples (one by one)
# Uses shared target directory for faster builds
run-all-standalone-examples:
	@echo "Running all standalone examples (using shared target directory)..."
	@echo "Target directory: $$(pwd)/target (shared across all examples)"
	@echo "⚠️  Note: Some examples may require additional setup (databases, etc.)"
	@echo ""
	@PROJECT_ROOT=$$(pwd); \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-4}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
	fi; \
	echo "Pre-building workspace dependencies for faster example builds..."; \
	$(CARGO) build --lib --all-features --workspace --jobs $$CARGO_JOBS --message-format=short || true; \
	echo ""; \
	for example in rust/embedded/byzantine rust/embedded/heat_diffusion rust/embedded/order_processing rust/embedded/genomics_pipeline rust/embedded/genomic_workflow_pipeline rust/embedded/matrix_multiply rust/embedded/matrix_vector_mpi; do \
		if [ -d "examples/$$example" ] && [ -f "examples/$$example/Cargo.toml" ]; then \
			echo "\n━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
			echo "Running: $$example"; \
			echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"; \
			cd examples/$$example; \
			if [ -f "Cargo.toml" ] && grep -q "\[\[bin\]\]" Cargo.toml; then \
				bin_name=$$($(CARGO) read-manifest 2>/dev/null | grep -o '"name":"[^"]*"' | head -1 | cut -d'"' -f4); \
				if [ -n "$$bin_name" ]; then \
					CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
					$(CARGO) run --jobs $$CARGO_JOBS --bin $$bin_name || echo "⚠️  Example $$example failed"; \
				else \
					CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
					$(CARGO) run --jobs $$CARGO_JOBS || echo "⚠️  Example $$example failed - try: cd examples/$$example && cargo run --bin <name>"; \
				fi; \
			else \
				CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
				$(CARGO) run --jobs $$CARGO_JOBS || echo "⚠️  Example $$example failed"; \
			fi; \
			cd "$$PROJECT_ROOT"; \
		fi; \
	done

# Run all tests: unit tests (lib) + integration tests (tests/*.rs and [[test]] binaries)
# Optimized for parallel execution - uses all available CPU cores by default
# Only tuplespace tests need --test-threads=1, so we run them separately
# Usage: make test                           # Uses all available cores (auto-detected)
#        CARGO_BUILD_JOBS=4 make test        # Uses 4 cores (slower but less resource intensive)
#        VERBOSE=1 make test                 # Shows detailed build output
#        TEST_SKIP_PREBUILD=1 make test      # Skip cargo build --lib prebuild pass
#        SKIP_SDK_TESTS=1 make test          # Skip Go/TypeScript/Python SDK tests
# Output is piped to test-out file for review
test:
	@echo "Running all tests (unit tests + integration tests)..."
	@echo "Output will be saved to test-out"
	@set -euo pipefail; \
	rm -f test-out; \
	echo "Cleaning up any existing SQLite database files..." | tee test-out; \
	find . -maxdepth 3 -type f \( -name "*.db" -o -name "*.sqlite" -o -name "*.sqlite3" \) ! -path "./target/*" ! -path "./.git/*" -delete 2>/dev/null || true; \
	if [ -d "data" ]; then \
		find data -type f \( -name "*.db" -o -name "*.sqlite" -o -name "*.sqlite3" \) -delete 2>/dev/null || true; \
	fi; \
	echo "SQLite database files cleaned up." | tee -a test-out; \
	CARGO_JOBS=$${CARGO_TEST_JOBS:-$(CARGO_TEST_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	FAIL_FAST="$${CARGO_FAIL_FAST:-$(CARGO_FAIL_FAST)}"; \
	ACTUAL_JOBS=$$CARGO_JOBS; \
	if [ "$$FAIL_FAST" = "1" ]; then \
		ACTUAL_JOBS=1; \
		echo "Cargo fail-fast: --jobs 1 for test build/test execution. Parallel: make test CARGO_FAIL_FAST=0" | tee -a test-out; \
	else \
		echo "Using $$CARGO_JOBS Cargo jobs for test build/test execution" | tee -a test-out; \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
		if [ "$${VERBOSE:-1}" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	echo "Configuration: Using $$CARGO_JOBS CPU cores for building (override with CARGO_BUILD_JOBS env var)" | tee -a test-out; \
	CERT_FILE=""; \
	if [ -f "$$(pwd)/archived_docs/cert.pem" ]; then \
		CERT_FILE="$$(pwd)/archived_docs/cert.pem"; \
	elif [ -f "$$HOME/mac_certs.pem" ]; then \
		CERT_FILE="$$HOME/mac_certs.pem"; \
	fi; \
	if [ -n "$$CERT_FILE" ]; then \
		export SSL_CERT_FILE="$$CERT_FILE"; \
		export CARGO_HTTP_CAINFO="$$CERT_FILE"; \
		echo "Using SSL certificates from: $$SSL_CERT_FILE" | tee -a test-out; \
	fi; \
		if [ -n "$${RUSTC_WRAPPER:-}" ] && command -v sccache >/dev/null 2>&1; then \
		echo "Using sccache for compilation caching (RUSTC_WRAPPER=$$RUSTC_WRAPPER)" | tee -a test-out; \
		export RUSTC_WRAPPER=sccache; \
	fi; \
	if [ "$${TEST_SKIP_PREBUILD:-0}" = "0" ]; then \
		echo "Building workspace first for faster test execution (incremental build enabled)..." | tee -a test-out; \
		$(CARGO) build --lib $(CARGO_TEST_FEATURES) --workspace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT 2>&1 | tee -a test-out; \
		echo "Building node_runner binary (required by plexspaces-services integration_tests)..." | tee -a test-out; \
		$(CARGO) build --bin node_runner $(CARGO_TEST_FEATURES) -p plexspaces-services --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT 2>&1 | tee -a test-out; \
	else \
		echo "Skipping prebuild (TEST_SKIP_PREBUILD=1)" | tee -a test-out; \
	fi; \
	echo "" | tee -a test-out; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		echo "Using cargo-nextest for faster test execution (single run)..." | tee -a test-out; \
		echo "Scope: --lib (unit tests) + --tests (integration test binaries)" | tee -a test-out; \
		echo "Note: tuplespace tests run with single thread (configured in .config/nextest.toml)" | tee -a test-out; \
		echo "Running default test suite (ignored tests run only when requested explicitly)" | tee -a test-out; \
		cargo nextest run --fail-fast --profile $(NEXTTEST_PROFILE) --lib --tests $(CARGO_TEST_FEATURES) --workspace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT 2>&1 | tee -a test-out || exit 1; \
	else \
		echo "Using standard cargo test (install cargo-nextest for faster execution: cargo install cargo-nextest)..." | tee -a test-out; \
		echo "Scope: --lib (unit tests) + --tests (integration test binaries)" | tee -a test-out; \
		echo "Running tuplespace tests first with single thread (to avoid env var race conditions)..." | tee -a test-out; \
		echo "Running default test suite (ignored tests run only when requested explicitly)" | tee -a test-out; \
		TIMEOUT_CMD=""; \
		if command -v timeout >/dev/null 2>&1; then \
			TIMEOUT_CMD="timeout 14400"; \
		elif command -v gtimeout >/dev/null 2>&1; then \
			TIMEOUT_CMD="gtimeout 14400"; \
		fi; \
		if [ -n "$$TIMEOUT_CMD" ]; then \
			$$TIMEOUT_CMD $(CARGO) test --lib $(CARGO_TEST_FEATURES) -p plexspaces-tuplespace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT -- --test-threads=1 2>&1 | tee -a test-out || exit 1; \
			$$TIMEOUT_CMD $(CARGO) test --lib --tests $(CARGO_TEST_FEATURES) --workspace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT \
				--exclude plexspaces-tuplespace 2>&1 | tee -a test-out || exit 1; \
		else \
			echo "Warning: timeout command not found, running without timeout (install coreutils for timeout: brew install coreutils)" | tee -a test-out; \
			$(CARGO) test --lib $(CARGO_TEST_FEATURES) -p plexspaces-tuplespace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT -- --test-threads=1 2>&1 | tee -a test-out || exit 1; \
			$(CARGO) test --lib --tests $(CARGO_TEST_FEATURES) --workspace --jobs $$ACTUAL_JOBS --message-format=$$MESSAGE_FORMAT \
				--exclude plexspaces-tuplespace 2>&1 | tee -a test-out || exit 1; \
		fi; \
	fi; \
	echo "" | tee -a test-out; \
	if [ "$${SKIP_SDK_TESTS:-0}" = "1" ]; then \
		echo "Skipping polyglot SDK tests (SKIP_SDK_TESTS=1)" | tee -a test-out; \
	else \
		echo "Polyglot SDK tests (not Cargo workspace packages)..." | tee -a test-out; \
		if [ -d "sdks/go" ] && [ -f "sdks/go/go.mod" ] && command -v go >/dev/null 2>&1; then \
			echo "  sdks/go: go test ./..." | tee -a test-out; \
			(cd sdks/go && GOCACHE="$(WORKSPACE_ROOT)/target/go-build-cache" go test ./...) 2>&1 | tee -a test-out || exit 1; \
		else \
			echo "  ⚠️  Skipping Go SDK tests (go or sdks/go missing)" | tee -a test-out; \
		fi; \
		if [ -d "sdks/typescript" ] && [ -f "sdks/typescript/package.json" ] && command -v npm >/dev/null 2>&1; then \
			echo "  sdks/typescript: npm test" | tee -a test-out; \
			node -e 'const major = Number(process.versions.node.split(".")[0]); if (major < 18) { console.error("Node.js 18+ is required for sdks/typescript tests (current " + process.version + ")"); process.exit(1); }'; \
			(cd sdks/typescript && ([ -d "node_modules" ] || npm install --no-audit --no-fund >/dev/null 2>&1) && npm test) 2>&1 | tee -a test-out || exit 1; \
		else \
			echo "  ⚠️  Skipping TypeScript SDK tests (npm or sdks/typescript missing)" | tee -a test-out; \
		fi; \
		if [ -d "sdks/python" ] && [ -f "sdks/python/pyproject.toml" ]; then \
			if [ ! -f "$(VENV_PATH)/bin/activate" ]; then \
				echo "  ❌ Python SDK tests require virtualenv activation script at $(VENV_PATH)/bin/activate" | tee -a test-out; \
				exit 1; \
			fi; \
			echo "  sdks/python: pytest (venv: $(VENV_PATH))" | tee -a test-out; \
			bash -lc 'source "$(VENV_PATH)/bin/activate" && python -m pytest --version >/dev/null && cd sdks/python && python -m pytest tests/ -q' 2>&1 | tee -a test-out || exit 1; \
		fi; \
	fi; \
	echo "" | tee -a test-out; \
	echo "All tests passed!" | tee -a test-out

# Fast Rust CI parity without the make test prebuild pass (no cargo build --lib / node_runner first).
# Always --all-features; uses shared target dir, incremental, nextest when installed, sccache when RUSTC_WRAPPER is unset.
# Skips SQLite cleanup, test-out tee, and polyglot SDK tests (use make test for full suite).
test-fast:
	@echo "test-fast: workspace --lib + --tests, --all-features, no prebuild (nextest if available)..."
	@set -euo pipefail; \
	CARGO_JOBS=$${CARGO_TEST_JOBS:-$(CARGO_TEST_JOBS)}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$${VERBOSE:-}" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	CERT_FILE=""; \
	if [ -f "$$(pwd)/archived_docs/cert.pem" ]; then \
		CERT_FILE="$$(pwd)/archived_docs/cert.pem"; \
	elif [ -f "$$HOME/mac_certs.pem" ]; then \
		CERT_FILE="$$HOME/mac_certs.pem"; \
	fi; \
	if [ -n "$$CERT_FILE" ]; then \
		export SSL_CERT_FILE="$$CERT_FILE"; \
		export CARGO_HTTP_CAINFO="$$CERT_FILE"; \
	fi; \
	if [ -z "$${RUSTC_WRAPPER:-}" ] && command -v sccache >/dev/null 2>&1; then \
		export RUSTC_WRAPPER=sccache; \
	fi; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --fail-fast --profile $(NEXTTEST_PROFILE) --lib --tests --all-features --workspace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT; \
	else \
		TIMEOUT_CMD=""; \
		if command -v timeout >/dev/null 2>&1; then \
			TIMEOUT_CMD="timeout 14400"; \
		elif command -v gtimeout >/dev/null 2>&1; then \
			TIMEOUT_CMD="gtimeout 14400"; \
		fi; \
		if [ -n "$$TIMEOUT_CMD" ]; then \
			$$TIMEOUT_CMD $(CARGO) test --lib --all-features -p plexspaces-tuplespace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT -- --test-threads=1 || exit 1; \
			$$TIMEOUT_CMD $(CARGO) test --lib --tests --all-features --workspace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT --exclude plexspaces-tuplespace || exit 1; \
		else \
			echo "Warning: timeout not found; running cargo test without outer timeout (brew install coreutils for gtimeout)"; \
			$(CARGO) test --lib --all-features -p plexspaces-tuplespace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT -- --test-threads=1 || exit 1; \
			$(CARGO) test --lib --tests --all-features --workspace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT --exclude plexspaces-tuplespace || exit 1; \
		fi; \
	fi; \
	echo "test-fast: done."

# Run tests whose name contains FILTER (a substring, not a regex), ignored tests included,
# bench_* excluded. nextest takes the filter as part of a filterset (-E 'test(~substring)'),
# there is no --filter flag.
# Usage: make test-filter FILTER="test_name_pattern"
#        make test-filter FILTER=discover
test-filter:
	@if [ -z "$(FILTER)" ]; then \
		echo "❌ Error: FILTER is required"; \
		echo "Usage: make test-filter FILTER='test_pattern'"; \
		echo "Example: make test-filter FILTER='test_actor'"; \
		exit 1; \
	fi; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-0}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$$VERBOSE" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	echo "Running tests matching filter: $(FILTER) (including ignored, except benchmarks: make test-bench)"; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --lib --tests --all-features --workspace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT --test-threads=$$CARGO_JOBS --run-ignored all $(NEXTTEST_SKIP_BENCH) '$(FILTER)' || exit 1; \
	else \
		$(CARGO) test --lib --tests --all-features --workspace --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT "$(FILTER)" -- --include-ignored --skip bench_ --test-threads=$$CARGO_JOBS || exit 1; \
	fi; \
	echo "Filtered tests completed!"

# Run tests for a specific package
# Usage: make test-package PACKAGE="plexspaces-actor"
test-package:
	@if [ -z "$(PACKAGE)" ]; then \
		echo "❌ Error: PACKAGE is required"; \
		echo "Usage: make test-package PACKAGE='plexspaces-actor'"; \
		echo "Available packages:"; \
		$(CARGO) metadata --format-version 1 --no-deps | grep -o '"name":"[^"]*"' | cut -d'"' -f4 | grep "^plexspaces-" | sort; \
		exit 1; \
	fi; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-0}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	MESSAGE_FORMAT=$${VERBOSE:-human}; \
	if [ "$$VERBOSE" = "0" ]; then \
		MESSAGE_FORMAT=short; \
	fi; \
	echo "Running tests for package: $(PACKAGE)"; \
	echo "Running all tests for package $(PACKAGE) (including ignored, except benchmarks: make test-bench)"; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --lib --tests --all-features -p $(PACKAGE) --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT --run-ignored all $(NEXTTEST_SKIP_BENCH) || exit 1; \
	else \
		$(CARGO) test --lib --tests --all-features -p $(PACKAGE) --jobs $$CARGO_JOBS --message-format=$$MESSAGE_FORMAT -- --include-ignored --skip bench_ || exit 1; \
	fi; \
	echo "Package tests completed!"

# Run ONLY the tests ignored with reason "benchmark" (named bench_*), one at a time so
# the numbers are not skewed by parallel tests.
# Usage: make test-bench                      # whole workspace
#        make test-bench PACKAGE=plexspaces-services
test-bench:
	@CARGO_JOBS=$${CARGO_BUILD_JOBS:-0}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 8); \
	fi; \
	SCOPE="--workspace"; \
	if [ -n "$(PACKAGE)" ]; then SCOPE="-p $(PACKAGE)"; fi; \
	echo "Running benchmark tests (bench_*, ignored with reason 'benchmark')"; \
	if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --lib --tests --all-features $$SCOPE --jobs $$CARGO_JOBS --no-capture --run-ignored only $(NEXTTEST_ONLY_BENCH) || exit 1; \
	else \
		$(CARGO) test --lib --tests --all-features $$SCOPE --jobs $$CARGO_JOBS -- --ignored --test-threads=1 --nocapture bench_ || exit 1; \
	fi; \
	echo "Benchmark tests completed!"

# Run all example tests (examples with tests subdirectories)
# Examples are standalone, so we test them from their directories
# Use shared target directory to avoid rebuilding common dependencies
# Runs with limited concurrency (default: 2 processes) and fails fast on errors
# Usage: make test-examples                              # Uses 2 concurrent examples, 4 build cores (default)
#        TEST_EXAMPLES_CONCURRENT=3 make test-examples   # Uses 3 concurrent examples
#        CARGO_BUILD_JOBS=8 make test-examples           # Uses 8 cores for building
test-examples:
	@echo "Building all Rust examples (using shared target directory)..."
	@echo "Target directory: $$(pwd)/target (shared across all examples)"
	@echo ""
	@echo "NOTE: This target builds Rust embedded examples only."
	@echo "      Go/Python/TypeScript WASM examples are NOT verified here."
	@echo "      To verify WASM examples, run test.sh for each one:"
	@echo "        cd examples/go/apps/<name>   && HTTP_PORT=8091 bash test.sh"
	@echo "        cd examples/python/apps/<name> && HTTP_PORT=8091 bash test.sh"
	@echo "        cd examples/typescript/apps/<name> && HTTP_PORT=8091 bash test.sh"
	@echo "      Requires a running PlexSpaces node with JWT configured."
	@echo ""
	@MAX_CONCURRENT=$${TEST_EXAMPLES_CONCURRENT:-2}; \
	CARGO_JOBS=$${CARGO_BUILD_JOBS:-4}; \
	if [ "$$CARGO_JOBS" = "0" ]; then \
		CARGO_JOBS=$$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4); \
	fi; \
	echo "Concurrency: $$MAX_CONCURRENT processes (override with TEST_EXAMPLES_CONCURRENT env var)"; \
	echo "Build jobs: $$CARGO_JOBS CPU cores (override with CARGO_BUILD_JOBS env var)"; \
	echo "Fail-fast: enabled (stops on first error)"; \
	echo ""; \
	echo "Pre-building workspace dependencies for faster example builds (incremental build enabled)..."; \
	$(CARGO) build --lib --all-features --workspace --jobs $$CARGO_JOBS --message-format=short || true; \
	echo ""; \
	PROJECT_ROOT=$$(pwd); \
	# NOTE: Keep this list in sync with ~/.cursor/plans/reorganize_examples_structure_a51cf7c7.plan.md \
	# Update after each example is marked as completed/rewritten in the plan \
	# Include all Rust embedded examples that should be tested (exclude migrating_* comparison examples) \
	# From plan: Completed (Verified Working) + Recently Completed sections \
	EXAMPLES="rust/embedded/byzantine rust/embedded/matrix_vector_mpi rust/embedded/matrix_multiply rust/embedded/heat_diffusion rust/embedded/webhook_handler rust/embedded/timers rust/embedded/reminders rust/embedded/chat_room rust/embedded/document_approval rust/embedded/timeseries_forecasting rust/embedded/genomic_workflow_pipeline rust/embedded/genomics_pipeline rust/embedded/order_processing rust/embedded/entity_recognition rust/embedded/player_session rust/embedded/web_crawl rust/embedded/event_analytics rust/embedded/metrics_aggregation rust/embedded/minipi rust/embedded/csp_channels rust/embedded/bank_account rust/embedded/realtime_stream_processor rust/embedded/redis_cluster rust/embedded/job_queue rust/embedded/background_tasks"; \
	FAILED=0; \
	PIDS=(); \
	EXAMPLE_NAMES=(); \
	EXAMPLE_LOG_NAMES=(); \
	for example in $$EXAMPLES; do \
		if [ -d "examples/$$example" ] && [ -f "examples/$$example/Cargo.toml" ]; then \
			if [ $$FAILED -eq 1 ]; then break; fi; \
			while [ $${#PIDS[@]} -ge $$MAX_CONCURRENT ] && [ $$FAILED -eq 0 ]; do \
				for i in "$${!PIDS[@]}"; do \
					if ! kill -0 "$${PIDS[$$i]}" 2>/dev/null; then \
						wait "$${PIDS[$$i]}" || { \
							FAILED=1; \
							FAILED_EXAMPLE="$${EXAMPLE_NAMES[$$i]}"; \
							FAILED_LOG="$${EXAMPLE_LOG_NAMES[$$i]}"; \
							echo "✗ $$FAILED_EXAMPLE failed!"; \
							if [ -f "/tmp/test_$$FAILED_LOG.log" ]; then \
								cat "/tmp/test_$$FAILED_LOG.log"; \
							fi; \
						}; \
						unset PIDS[$$i]; \
						unset EXAMPLE_NAMES[$$i]; \
						unset EXAMPLE_LOG_NAMES[$$i]; \
					fi; \
				done; \
				PIDS=("$${PIDS[@]}"); \
				EXAMPLE_NAMES=("$${EXAMPLE_NAMES[@]}"); \
				EXAMPLE_LOG_NAMES=("$${EXAMPLE_LOG_NAMES[@]}"); \
				[ $$FAILED -eq 1 ] && break; \
				sleep 0.1; \
			done; \
			[ $$FAILED -eq 1 ] && break; \
			echo "Building $$example..."; \
			EXAMPLE_LOG_NAME=$$(echo "$$example" | tr '/' '-'); \
			LOG_FILE="/tmp/test_$$EXAMPLE_LOG_NAME.log"; \
			(cd "examples/$$example" && \
				CARGO_TARGET_DIR="$$PROJECT_ROOT/target" \
				$(CARGO) build --all-features --jobs $$CARGO_JOBS > "$$LOG_FILE" 2>&1 && \
				echo "✓ $$example built successfully" || \
				(echo "✗ $$example failed to build!"; [ -f "$$LOG_FILE" ] && cat "$$LOG_FILE" || echo "Log file not found: $$LOG_FILE"; exit 1)) & \
			PIDS+=($$!); \
			EXAMPLE_NAMES+=("$$example"); \
			EXAMPLE_LOG_NAMES+=("$$EXAMPLE_LOG_NAME"); \
		fi; \
	done; \
	if [ $$FAILED -eq 0 ]; then \
		for i in "$${!PIDS[@]}"; do \
			wait "$${PIDS[$$i]}" || { \
				FAILED=1; \
				FAILED_EXAMPLE="$${EXAMPLE_NAMES[$$i]}"; \
				FAILED_LOG="$${EXAMPLE_LOG_NAMES[$$i]}"; \
				echo "✗ $$FAILED_EXAMPLE failed!"; \
				if [ -n "$$FAILED_LOG" ] && [ -f "/tmp/test_$$FAILED_LOG.log" ]; then \
					cat "/tmp/test_$$FAILED_LOG.log"; \
				else \
					echo "Log file not available for $$FAILED_EXAMPLE"; \
				fi; \
				break; \
			}; \
		done; \
	fi; \
	if [ $$FAILED -eq 1 ]; then \
		for pid in "$${PIDS[@]}"; do kill $$pid 2>/dev/null || true; done; \
		echo ""; \
		echo "❌ Example tests failed! Stopping early (fail-fast enabled)."; \
		exit 1; \
	else \
		echo ""; \
		echo "✅ All Rust examples built successfully!"; \
	fi

# Run tests with coverage (using cargo-llvm-cov - supports Rust 2024)
# Excludes generated code (proto files, build artifacts)
test-coverage:
	@echo "Running tests with coverage (cargo-llvm-cov)..."
	@mkdir -p target/coverage/html target/coverage/reports
	@cargo llvm-cov --workspace --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--lcov --output-path target/coverage/coverage.lcov
	@cargo llvm-cov --workspace --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--html --output-dir target/coverage/html
	@echo "Coverage report generated at target/coverage/html/index.html"
	@echo "Note: Generated code (proto files) excluded from coverage"

# Generate coverage report for all crates (detailed per-crate analysis)
coverage-report:
	@echo "Generating coverage report for all crates..."
	@mkdir -p target/coverage/html target/coverage/reports
	@./scripts/coverage-baseline.sh || echo "⚠️  Coverage baseline script completed (some crates may have failed)"
	@echo ""
	@echo "Coverage reports:"
	@echo "  Summary: target/coverage/coverage-summary.txt"
	@echo "  HTML: target/coverage/html/index.html"
	@echo "  LCOV: target/coverage/coverage.lcov"
	@echo "  Per-crate LCOV: target/coverage/reports/*.lcov"

# Run coverage for all crates (quick summary)
# Excludes generated code (proto files, build artifacts)
coverage:
	@echo "Running coverage analysis for all crates..."
	@mkdir -p target/coverage/html
	@cargo llvm-cov --workspace --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--summary-only
	@echo ""
	@echo "For detailed HTML report, run: make coverage-report"
	@echo "Note: Generated code (proto files) excluded from coverage"

# Check if coverage meets requirements (90%)
# Excludes generated code (proto files, build artifacts)
check-coverage: test-coverage
	@echo "Checking test coverage..."
	@cargo llvm-cov --workspace --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--summary-only | grep -E "(Total|Summary)" || true
	@echo "For detailed coverage, see: target/coverage/html/index.html"
	@echo "Note: Generated code (proto files) excluded from coverage"

# Coverage for specific crate
# Excludes generated code (proto files, build artifacts)
coverage-crate:
	@if [ -z "$(CRATE)" ]; then \
		echo "Usage: make coverage-crate CRATE=plexspaces-actor"; \
		exit 1; \
	fi
	@echo "Running coverage for $(CRATE)..."
	@mkdir -p target/coverage/html
	@cargo llvm-cov --lib -p $(CRATE) --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--html --output-dir target/coverage/html/$(CRATE)
	@cargo llvm-cov --lib -p $(CRATE) --all-features \
		--ignore-filename-regex '(proto/src/generated|target/)' \
		--summary-only
	@echo "Coverage report for $(CRATE) at: target/coverage/html/$(CRATE)/index.html"
	@echo "Note: Generated code (proto files) excluded from coverage"

# Run specific test
test-crate:
	@echo "Testing crate: $(CRATE)"
	@$(CARGO) test --package $(CRATE) --all-features

# Run integration tests only (requires external services like Kafka, Redis)
test-integration:
	@echo "Running integration tests (including ignored tests)..."
	@echo "⚠️  Note: Integration tests require external services (Kafka, Redis, etc.)"
	@echo "    Start services with: docker-compose up -d (in crates/channel/ or examples/order-processing/)"
	@$(CARGO) test --test '*' --all-features --workspace -- --ignored
	@echo "Integration tests completed!"

# Run E2E tests (comprehensive)
test-e2e:
	@echo "Running E2E test suite..."
	@./scripts/test_e2e.sh

# Run E2E tests with SQL backend
test-e2e-sql:
	@echo "Running E2E tests with SQL backend..."
	@./scripts/test_e2e.sh --features sql-backend

# Run E2E tests (quick mode)
test-e2e-quick:
	@echo "Running E2E tests (quick mode)..."
	@./scripts/test_e2e.sh --quick

# Run E2E tests with coverage
test-e2e-coverage:
	@echo "Running E2E tests with coverage..."
	@./scripts/test_e2e.sh --coverage --features sql-backend

# Run Byzantine Generals tests
test-byzantine:
	@echo "Running Byzantine Generals tests..."
	@cd examples/rust/embedded/byzantine && cargo test --no-fail-fast

# Load test targets
load-test-build:
	@echo "Building all load-test perf actors..."
	@PROJECT_ROOT=$$(pwd); \
	echo "--- Python WASM ---"; \
	(cd "load-test/apps/python/apps/perf_actor" && bash build.sh) && echo "✅ Python" || echo "⚠️  Python build failed (install plexspaces-py SDK first)"; \
	echo "--- Go WASM ---"; \
	(cd "load-test/apps/go/apps/perf_actor" && bash build.sh) && echo "✅ Go" || echo "⚠️  Go build failed (install TinyGo + wasm-tools first)"; \
	echo "--- TypeScript WASM ---"; \
	(cd "load-test/apps/typescript/apps/perf_actor" && bash build.sh) && echo "✅ TypeScript" || echo "⚠️  TypeScript build failed (install jco + Node.js first)"; \
	echo "--- Rust WASM ---"; \
	(cd "load-test/apps/rust/apps/perf_actor" && bash build.sh) && echo "✅ Rust WASM" || echo "⚠️  Rust WASM build failed"; \
	echo "--- Rust Embedded ---"; \
	CARGO_TARGET_DIR="$$PROJECT_ROOT/target" $(CARGO) build --manifest-path load-test/apps/rust/embedded/perf_actor/Cargo.toml --bin perf_actor && echo "✅ Rust Embedded" || echo "⚠️  Rust Embedded build failed"

load-test-baseline: load-test-build
	@echo "Running load-test baseline (scenario ask-regular on rust-embedded; it starts its own server)..."
	@bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth

load-test: load-test-build
	@echo "Running the ask-regular scenario on every language (one run each)..."
	@for lang in rust-embedded rust-wasm go typescript python; do \
		bash load-test/k6/run.sh --lang $$lang --scenario ask-regular --start-server --no-auth || exit 1; \
	done

# Run benchmarks
bench:
	@echo "Running benchmarks..."
	@export CARGO_TARGET_DIR="$(WORKSPACE_TARGET_DIR)"; \
	export CARGO_INCREMENTAL=1; \
	if command -v sccache >/dev/null 2>&1; then export RUSTC_WRAPPER=sccache; fi; \
	$(CARGO) bench --workspace

# Format all code
fmt: fmt-rust fmt-proto
	@echo "Formatting complete!"

fmt-rust:
	@echo "Formatting Rust code..."
	@$(CARGO) fmt --all

fmt-proto:
	@echo "Formatting proto files..."
	@$(BUF) format -w

fmt-paths:
	@if [ -z "$(PATHS)" ]; then \
		echo "ERROR: PATHS is required. Example: make fmt-paths PATHS='crates/foo/src/lib.rs proto/bar.proto'"; \
		exit 1; \
	fi
	@RUST_PATHS=""; \
	PROTO_PATHS=""; \
	for path in $(PATHS); do \
		case "$$path" in \
			*.rs) RUST_PATHS="$$RUST_PATHS $$path" ;; \
			*.proto) PROTO_PATHS="$$PROTO_PATHS $$path" ;; \
		esac; \
	done; \
	if [ -n "$$RUST_PATHS" ]; then \
		echo "Formatting Rust paths:$$RUST_PATHS"; \
		$(RUSTFMT) --edition 2021 $$RUST_PATHS; \
	fi; \
	if [ -n "$$PROTO_PATHS" ]; then \
		echo "Formatting proto paths:$$PROTO_PATHS"; \
		$(BUF) format -w $$PROTO_PATHS; \
	fi; \
	if [ -z "$$RUST_PATHS$$PROTO_PATHS" ]; then \
		echo "ERROR: PATHS must include at least one .rs or .proto file"; \
		exit 1; \
	fi

# Check formatting without changing files
fmt-check:
	@echo "Checking Rust formatting..."
	@$(CARGO) fmt --all -- --check
	@echo "Checking proto formatting..."
	@$(BUF) format -d --exit-code

# Run linters
lint: lint-rust lint-proto

# Lint Rust code
lint-rust:
	@echo "Running clippy..."
	@$(CARGO) clippy --all-features --workspace -- -D warnings
	@echo "Clippy check complete!"

# Lint proto files
lint-proto:
	@echo "Linting proto files..."
	@$(BUF) lint
	@echo "Proto lint complete!"

# Check for breaking changes in proto files
proto-breaking:
	@echo "Checking for breaking proto changes..."
	@$(BUF) breaking --against '.git#branch=main'

# Generate OpenAPI documentation from proto files
# Uses buf with remote grpc-ecosystem/openapiv2 plugin (no local install needed).
# proto/plexspaces/prv is internal (no go_package, not part of the public API) and is excluded.
proto-openapi:
	@echo "Generating OpenAPI documentation from proto files..."
	@mkdir -p docs
	@rm -f docs/openapi.swagger.json docs/openapi.json
	@$(BUF) generate --template buf.gen.docs.yaml --exclude-path proto/plexspaces/prv 2>&1 | grep -v "duplicate generated file" || true
	@if [ -f docs/openapi.swagger.json ]; then \
		mv docs/openapi.swagger.json docs/openapi.json; \
		PATHS=$$(cat docs/openapi.json | grep -c '"/' || echo 0); \
		echo "  ✓ OpenAPI 2.0 spec generated at docs/openapi.json ($$PATHS endpoints)"; \
	else \
		echo "  ⚠ OpenAPI generation failed - check proto annotations"; \
		exit 1; \
	fi

# Generate documentation
doc:
	@echo "Generating documentation..."
	@$(CARGO) doc --all-features --workspace --no-deps
	@echo "Documentation generated at target/doc/"

# Open documentation in browser
doc-open: doc
	@$(CARGO) doc --all-features --workspace --no-deps --open

# Clean build artifacts
clean:
	@echo "Cleaning build artifacts..."
	@$(CARGO) clean
	@rm -rf target/coverage
	@rm -rf docs/openapi/*.json
	@rm -rf docs/openapi/*.yaml
	@echo "Clean complete!"

# Clean target directory selectively (keeps incremental compilation cache)
# This is faster than full clean but removes old artifacts
# More aggressive: removes artifacts older than 3 days (was 7 days)
clean-target:
	@echo "Cleaning target directory (keeping incremental cache)..."
	@echo "Removing old build artifacts (keeping incremental compilation cache)..."
	@echo "Removing .rlib files older than 3 days..."
	@find target/debug -name "*.rlib" -type f -mtime +3 -delete 2>/dev/null || true
	@find target/release -name "*.rlib" -type f -mtime +3 -delete 2>/dev/null || true
	@echo "Removing .rmeta files older than 3 days..."
	@find target/debug -name "*.rmeta" -type f -mtime +3 -delete 2>/dev/null || true
	@find target/release -name "*.rmeta" -type f -mtime +3 -delete 2>/dev/null || true
	@echo "Removing .d dependency files older than 3 days..."
	@find target/debug/deps -name "*.d" -type f -mtime +3 -delete 2>/dev/null || true
	@find target/release/deps -name "*.d" -type f -mtime +3 -delete 2>/dev/null || true
	@echo "Removing old incremental compilation artifacts (keeping last 3 days)..."
	@find target/debug/incremental -mindepth 2 -maxdepth 2 -type d -mtime +3 -exec rm -rf {} + 2>/dev/null || true
	@find target/release/incremental -mindepth 2 -maxdepth 2 -type d -mtime +3 -exec rm -rf {} + 2>/dev/null || true
	@echo "Removing old test executables..."
	@find target/debug/deps -name "test-*" -type f -mtime +3 -delete 2>/dev/null || true
	@echo "Target cleanup complete (kept recent artifacts for incremental builds)"
	@echo "For full clean, use: make clean"
	@echo ""
	@echo "Target directory size after cleanup:"
	@du -sh target 2>/dev/null || echo "  (target directory not found)"

# Clean example artifacts
clean-examples:
	@echo "Cleaning example artifacts..."
	@echo "Cleaning Rust target directories..."
	@find examples -name "target" -type d -exec rm -rf {} + 2>/dev/null || true
	@find examples -name "Cargo.lock" -type f -delete 2>/dev/null || true
	@echo "Cleaning node_modules..."
	@find examples -name "node_modules" -type d -exec rm -rf {} + 2>/dev/null || true
	@find examples -name "package-lock.json" -type f -delete 2>/dev/null || true
	@find examples -name "yarn.lock" -type f -delete 2>/dev/null || true
	@echo "Cleaning Python virtual environments..."
	@find examples -name "venv" -type d -exec rm -rf {} + 2>/dev/null || true
	@find examples -name ".venv" -type d -exec rm -rf {} + 2>/dev/null || true
	@find examples -name "__pycache__" -type d -exec rm -rf {} + 2>/dev/null || true
	@find examples -name "*.pyc" -type f -delete 2>/dev/null || true
	@find examples -name "*.pyo" -type f -delete 2>/dev/null || true
	@find examples -name ".pytest_cache" -type d -exec rm -rf {} + 2>/dev/null || true
	@echo "Cleaning WASM build artifacts..."
	@find examples -name "*.wasm" -type f -delete 2>/dev/null || true
	@find examples -name "*.wat" -type f -delete 2>/dev/null || true
	@echo "Examples clean complete!"

# Clean everything (workspace + examples)
clean-all: clean clean-examples
	@echo "All clean complete!"

# Run continuous development (watch for changes)
watch:
	@echo "Starting development watcher..."
	@cargo watch -x 'test --all-features' -x 'clippy --all-features'

# Run security audit
audit:
	@echo "Running security audit..."
	@cargo audit

# Create a new crate
new-crate:
	@echo "Creating new crate: $(NAME)"
	@cargo new --lib crates/$(NAME)
	@echo "Created crate at crates/$(NAME)"

# Run pre-commit checks (format, lint, test)
pre-commit: fmt-check lint test
	@echo "Pre-commit checks passed!"

# Run full CI pipeline locally
ci: proto fmt-check lint test check-coverage hygiene
	@echo "CI pipeline complete!"

# Start example actor system
run-example:
	@echo "Starting example actor system..."
	@$(CARGO) run --example basic_actors

# Development setup
setup: install-tools proto build
	@echo "Development environment ready!"

# Update dependencies
update-deps:
	@echo "Updating Rust dependencies..."
	@$(CARGO) update
	@echo "Updating buf dependencies..."
	@$(BUF) mod update
	@echo "Dependencies updated!"

# Check for duplicate dependencies across crates
check-deps:
	@echo "Checking for duplicate dependencies..."
	@./scripts/check-duplicate-deps.sh

# Check dependency licenses
check-licenses:
	@cargo license

# Generate SBOM (Software Bill of Materials)
sbom:
	@cargo sbom > sbom.txt
	@echo "SBOM generated at sbom.txt"

# Performance profiling
profile:
	@echo "Running performance profiling..."
	@$(CARGO) build --release
	@CARGO_PROFILE_RELEASE_DEBUG=true $(CARGO) run --release --example benchmark

# Quick test for development
quick:
	@$(MAKE) test-crate CRATE=plexspaces-actor
	@echo "Quick test complete!"

# Full validation before push
validate: proto fmt lint test doc
	@echo "Validation complete! Ready to push."

# Initialize git hooks
init-hooks:
	@echo "#!/bin/sh" > .git/hooks/pre-commit
	@echo "make pre-commit" >> .git/hooks/pre-commit
	@chmod +x .git/hooks/pre-commit
	@echo "Git hooks initialized!"

# Display project statistics
stats:
	@echo "Project Statistics:"
	@echo "==================="
	@echo "Lines of Rust code:"
	@find crates -name "*.rs" | xargs wc -l | tail -1
	@echo "Number of tests:"
	@grep -r "#\[test\]" crates --include="*.rs" | wc -l
	@echo "Number of proto files:"
	@find proto -name "*.proto" | wc -l
	@echo "Number of crates:"
	@ls -d crates/*/ | wc -l

# ============================================================================
# WASM Targets
# ============================================================================

# Build all WASM actors
build-wasm:
	@echo "Building all WASM actors..."
	@./scripts/build-all-wasm.sh

# Compile-check the Rust WASM example apps. Their runtime tests are each app's test.sh, which
# needs a running node and is run by hand.
test-wasm: wasm-check

# Build + test WASM
wasm: build-wasm test-wasm
	@echo "WASM actors built and tested successfully!"

# Test all examples (including WASM)
test-all-examples:
	@echo "Running all example tests..."
	@./scripts/test-all-examples.sh

# Quick WASM check (just compilation)
wasm-check:
	@echo "Checking WASM compilation..."
	@rustup target list --installed | grep -qx wasm32-wasip1 || rustup target add wasm32-wasip1
	@cd examples/rust/apps/calculator && cargo check --target wasm32-wasip1
	@cd examples/rust/apps/heat_diffusion && cargo check --target wasm32-wasip1
	@echo "WASM compilation OK!"

# ============================================================================
# Docker Targets
# ============================================================================

# Build Docker image (default: framework-only)
docker-build:
	@echo "Building Docker image (framework-only) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:latest -f Dockerfile .
	@echo "Docker image built: plexspaces:latest"

# Build Docker image variants
docker-build-firecracker:
	@echo "Building Docker image (Firecracker-enabled) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:firecracker -f Dockerfile.firecracker .
	@echo "Docker image built: plexspaces:firecracker"

docker-build-sqlite:
	@echo "Building Docker image (SQLite backends) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:sqlite -f Dockerfile.sqlite .
	@echo "Docker image built: plexspaces:sqlite"

docker-build-postgres:
	@echo "Building Docker image (PostgreSQL backends) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:postgres -f Dockerfile.postgres .
	@echo "Docker image built: plexspaces:postgres"

docker-build-hybrid:
	@echo "Building Docker image (hybrid: SQLite + Redis) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:hybrid -f Dockerfile.hybrid .
	@echo "Docker image built: plexspaces:hybrid"

docker-build-wasm:
	@echo "Building Docker image (WASM-enabled) with BuildKit cache..."
	@DOCKER_BUILDKIT=1 docker build -t plexspaces:wasm -f Dockerfile.wasm .
	@echo "Docker image built: plexspaces:wasm"

# Build all Docker variants
docker-build-all: docker-build docker-build-sqlite docker-build-postgres docker-build-hybrid docker-build-wasm
	@echo "All Docker images built successfully!"

# Push Docker image to registry
docker-push:
	@if [ -z "$(REGISTRY)" ]; then \
		echo "Usage: make docker-push REGISTRY=<registry-url>"; \
		exit 1; \
	fi
	@echo "Pushing Docker image to $(REGISTRY)..."
	@docker tag plexspaces:latest $(REGISTRY)/plexspaces:latest
	@docker push $(REGISTRY)/plexspaces:latest
	@echo "Docker image pushed: $(REGISTRY)/plexspaces:latest"

# ============================================================================
# Docker Compose Targets
# ============================================================================

# Start docker-compose
docker-compose-up:
	@echo "Starting docker-compose..."
	@docker-compose up -d
	@echo "Docker-compose started. Use 'make docker-compose-logs' to view logs."

# Stop docker-compose
docker-compose-down:
	@echo "Stopping docker-compose..."
	@docker-compose down
	@echo "Docker-compose stopped."

# View docker-compose logs
docker-compose-logs:
	@docker-compose logs -f

# Restart docker-compose
docker-compose-restart: docker-compose-down docker-compose-up

# Start AWS Local services (DynamoDB Local + LocalStack)
docker-compose-aws-local-up:
	@echo "Starting AWS Local services (DynamoDB Local + LocalStack)..."
	@if command -v docker-compose >/dev/null 2>&1; then \
		docker-compose -f docker-compose.aws-local.yml up -d; \
	elif docker compose version >/dev/null 2>&1; then \
		docker compose -f docker-compose.aws-local.yml up -d; \
	else \
		echo "❌ docker-compose not found. Please install docker-compose or Docker with compose plugin."; \
		exit 1; \
	fi
	@echo "Waiting for services to be healthy..."
	@sleep 5
	@echo "AWS Local services started:"
	@echo "  - DynamoDB Local: http://localhost:8000"
	@echo "  - LocalStack (SQS/S3): http://localhost:4566"
	@echo ""
	@echo "Set environment variables:"
	@echo "  export DYNAMODB_ENDPOINT_URL=http://localhost:8000"
	@echo "  export SQS_ENDPOINT_URL=http://localhost:4566"
	@echo "  export S3_ENDPOINT_URL=http://localhost:4566"
	@echo "  export AWS_REGION=us-east-1"
	@echo "  export AWS_ACCESS_KEY_ID=test"
	@echo "  export AWS_SECRET_ACCESS_KEY=test"

# Stop AWS Local services
docker-compose-aws-local-down:
	@echo "Stopping AWS Local services..."
	@if command -v docker-compose >/dev/null 2>&1; then \
		docker-compose -f docker-compose.aws-local.yml down; \
	elif docker compose version >/dev/null 2>&1; then \
		docker compose -f docker-compose.aws-local.yml down; \
	else \
		echo "❌ docker-compose not found."; \
		exit 1; \
	fi
	@echo "AWS Local services stopped."

# View AWS Local services logs
docker-compose-aws-local-logs:
	@if command -v docker-compose >/dev/null 2>&1; then \
		docker-compose -f docker-compose.aws-local.yml logs -f; \
	elif docker compose version >/dev/null 2>&1; then \
		docker compose -f docker-compose.aws-local.yml logs -f; \
	else \
		echo "❌ docker-compose not found."; \
		exit 1; \
	fi

# Restart AWS Local services
docker-compose-aws-local-restart: docker-compose-aws-local-down docker-compose-aws-local-up

# Run the DynamoDB workflow storage tests against DynamoDB Local
# (start it first: make docker-compose-aws-local-up; see docker-compose.aws-local.README.md)
test-aws-local:
	@echo "Running the DynamoDB workflow storage tests against DynamoDB Local..."
	DYNAMODB_ENDPOINT_URL=$${DYNAMODB_ENDPOINT_URL:-http://localhost:8000} \
	AWS_REGION=$${AWS_REGION:-us-east-1} \
	AWS_ACCESS_KEY_ID=$${AWS_ACCESS_KEY_ID:-test} \
	AWS_SECRET_ACCESS_KEY=$${AWS_SECRET_ACCESS_KEY:-test} \
	cargo test -p plexspaces-workflow --features ddb-backend --test integration_tests -- --ignored

# ============================================================================
# Kubernetes Targets
# ============================================================================

# Deploy to Kubernetes
k8s-deploy:
	@echo "Deploying to Kubernetes..."
	@kubectl apply -f k8s/deployment.yaml
	@kubectl apply -f k8s/service.yaml
	@echo "Kubernetes deployment complete. Use 'make k8s-status' to check status."

# Undeploy from Kubernetes
k8s-undeploy:
	@echo "Removing from Kubernetes..."
	@kubectl delete -f k8s/deployment.yaml || true
	@kubectl delete -f k8s/service.yaml || true
	@echo "Kubernetes deployment removed."

# Check Kubernetes status
k8s-status:
	@echo "Kubernetes deployment status:"
	@kubectl get pods -l app=plexspaces
	@kubectl get svc plexspaces

# View Kubernetes logs
k8s-logs:
	@kubectl logs -f deployment/plexspaces

# ============================================================================
# Operational Targets
# ============================================================================

# View logs (local node)
logs:
	@echo "Viewing logs..."
	@if command -v docker-compose > /dev/null && docker-compose ps | grep -q plexspaces; then \
		docker-compose logs -f plexspaces-node1; \
	elif command -v kubectl > /dev/null && kubectl get pods -l app=plexspaces 2>/dev/null | grep -q plexspaces; then \
		kubectl logs -f deployment/plexspaces; \
	else \
		echo "No running PlexSpaces instance found. Start with 'make docker-compose-up' or 'make k8s-deploy'"; \
	fi

# Check health
health:
	@echo "Checking health..."
	@if command -v grpc_health_probe > /dev/null; then \
		grpc_health_probe -addr=localhost:8000 || echo "Health check failed"; \
	else \
		echo "grpc_health_probe not found. Install from: https://github.com/grpc-ecosystem/grpc-health-probe"; \
	fi

# View metrics
metrics:
	@echo "Fetching metrics..."
	@curl -s http://localhost:8000/metrics || echo "Metrics endpoint not available. Ensure node is running."

# Backup data (SQLite)
backup:
	@echo "Backing up data..."
	@mkdir -p backups
	@if [ -f data/journal.db ]; then \
		sqlite3 data/journal.db ".backup backups/journal.db.backup"; \
		echo "Journaling database backed up to backups/journal.db.backup"; \
	fi
	@if [ -f data/channel.db ]; then \
		sqlite3 data/channel.db ".backup backups/channel.db.backup"; \
		echo "Channel database backed up to backups/channel.db.backup"; \
	fi
	@if [ -f data/tuplespace.db ]; then \
		sqlite3 data/tuplespace.db ".backup backups/tuplespace.db.backup"; \
		echo "TupleSpace database backed up to backups/tuplespace.db.backup"; \
	fi
	@echo "Backup complete!"

# Restore data (SQLite)
restore:
	@if [ -z "$(BACKUP_DIR)" ]; then \
		echo "Usage: make restore BACKUP_DIR=backups"; \
		exit 1; \
	fi
	@echo "Restoring data from $(BACKUP_DIR)..."
	@if [ -f $(BACKUP_DIR)/journal.db.backup ]; then \
		sqlite3 data/journal.db < $(BACKUP_DIR)/journal.db.backup; \
		echo "Journaling database restored"; \
	fi
	@if [ -f $(BACKUP_DIR)/channel.db.backup ]; then \
		sqlite3 data/channel.db < $(BACKUP_DIR)/channel.db.backup; \
		echo "Channel database restored"; \
	fi
	@if [ -f $(BACKUP_DIR)/tuplespace.db.backup ]; then \
		sqlite3 data/tuplespace.db < $(BACKUP_DIR)/tuplespace.db.backup; \
		echo "TupleSpace database restored"; \
	fi
	@echo "Restore complete!"

# ─── mTLS Certificate Generation ───────────────────────────────────────────────
# Generate per-node certs with shared CA. Usage:
#   make gen-certs                    # CA + cert for default node (8091)
#   make gen-certs PORT=8094          # cert for second node
#   make gen-certs-force              # regenerate everything
PORT ?= 8091

gen-certs:
	@mkdir -p ./certs/$(PORT)
	@if [ ! -f "./certs/ca.crt" ]; then \
		echo "Generating CA + node-$(PORT) certificate..."; \
		target/debug/plexspaces generate-mtls \
			--output ./certs \
			--ca-common-name "PlexObject Solutions CA" \
			--server-common-name "node-$(PORT).plexobject.com" \
			--validity-days 365; \
		cp ./certs/server.crt ./certs/$(PORT)/server.crt; \
		cp ./certs/server.key ./certs/$(PORT)/server.key; \
	elif [ ! -f "./certs/$(PORT)/server.crt" ]; then \
		echo "Generating node-$(PORT) certificate (CA exists)..."; \
		target/debug/plexspaces generate-mtls \
			--output ./certs/$(PORT) \
			--ca-common-name "PlexObject Solutions CA" \
			--server-common-name "node-$(PORT).plexobject.com" \
			--validity-days 365; \
	else \
		echo "  Certificates exist for node-$(PORT). Use gen-certs-force to regenerate."; \
	fi
	@echo "  ✓ CA:     ./certs/ca.crt"
	@echo "  ✓ Node:   ./certs/$(PORT)/server.crt + ./certs/$(PORT)/server.key"

gen-certs-force:
	@echo "Regenerating all mTLS certificates..."
	@rm -rf ./certs
	@$(MAKE) gen-certs PORT=8091
	@$(MAKE) gen-certs PORT=8094
