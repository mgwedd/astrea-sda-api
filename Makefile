# Astrea SDA API developer tasks. `make` lists them.

SUBJECT ?= admin_user
ROLE ?= admin
TTL ?= 3600
IMAGE ?= astrea-sda-api:latest

# Exact versions, so every machine and CI generate and build with the same tools.
FERN := npx --yes fern-api@5.143.1
# --local runs the generators in Docker on this machine instead of uploading the API to Fern.
CARGO_WATCH_VERSION := 8.5.3
CARGO_DENY_VERSION := 0.22.3

.DEFAULT_GOAL := help

.PHONY: help build prod prod-run dev dev-hot install install-dev keys hooks check fmt lint test \
	test-watch bench-views deny jwt qa qa-all smoke ui openapi openapi-update sdk sdk-ts sdk-python sdk-go sdk-java \
	sdk-rust logs urls stop clean deploy-check

help: ## List the targets
	@awk 'BEGIN {FS = ":.*## "} \
		/^##@ / {printf "\n%s\n", substr($$0, 5)} \
		/^[a-zA-Z_-]+:.*## / {printf "  %-14s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

##@ Setup

install-dev: keys hooks ## Create keys and .env, enable the git hooks, install cargo-watch and commitlint
	command -v cargo-watch > /dev/null || cargo install cargo-watch --version $(CARGO_WATCH_VERSION) --locked
	npm ci

install: ## Install the binary into ~/.cargo/bin
	cargo install --path . --locked

keys: ## Create .keys/ (JWT signing pair) and .env (compose passwords); keeps existing values
	@./scripts/setup-keys.sh

hooks: ## Enable the git hooks in .githooks
	@./scripts/setup-hooks.sh

##@ Run

dev-hot: ## API on the host with reload; PostgreSQL, Redis and Caddy in Docker
	@./scripts/docker-dev-hot.sh

dev: ## Everything in Docker, with reload
	@./scripts/docker-dev.sh

prod-run: ## Release image in production mode on this machine, with PostgreSQL, Redis and Caddy
	@./scripts/docker-prod.sh

ui: ## API on the host with in-memory storage and Swagger UI at http://localhost:8080
	@./scripts/dev-ui.sh

urls: ## Print the local addresses
	@echo "Gateway (all stacks)   https://sda.localtest.me:8443   https://localhost:8443"
	@echo "API, dev and prod-run  http://localhost:8880"
	@echo "API, dev-hot and ui    http://localhost:8080"
	@echo "Paths                  /  /docs  /viewer  /v1/...  /health  /ready"

logs: ## Follow the container logs of prod-run
	docker compose logs -f

stop: ## Stop the containers of every stack (volumes are kept)
	-docker compose --profile local down
	-docker compose -f docker-compose.dev.yml down
	-docker compose -f docker-compose.dev-hot.yml down

clean: stop ## Stop the containers and delete target/
	cargo clean

##@ Build

build: ## Build the production image; the tests run inside the build (IMAGE=name:tag)
	@./scripts/docker-build.sh $(IMAGE)

prod: build ## Alias for build

##@ Checks

check: ## Compile without producing binaries
	cargo check --offline

fmt: ## Format the Rust code
	cargo fmt

lint: ## Clippy with warnings as errors
	cargo clippy --all-targets --all-features --offline -- -D warnings

test: ## Run the test suite
	cargo test --offline

test-watch: ## Run the test suite on every change
	cargo watch -x 'test --offline'

openapi: ## Check that api-docs/openapi.json matches the code
	cargo test --offline --test openapi_contract_tests

openapi-update: ## Rewrite api-docs/openapi.json from the code
	UPDATE_OPENAPI=1 cargo test --offline --test openapi_contract_tests

deny: ## Check dependencies for advisories, licences and sources (deny.toml)
	@command -v cargo-deny > /dev/null || { \
		echo "cargo-deny is missing: cargo install cargo-deny --version $(CARGO_DENY_VERSION) --locked"; exit 1; }
	cargo deny --locked check

bench-views: ## Measure the compute cost of the views
	cargo test --test view_benchmarks_tests --release --offline -- --ignored --nocapture

deploy-check: ## Lint the Helm chart and check Terraform formatting
	helm lint deploy/helm/astrea-sda-api
	helm lint deploy/helm/astrea-sda-api -f deploy/helm/astrea-sda-api/values-airgap.yaml
	terraform fmt -check -recursive deploy/terraform

##@ Test a running API

jwt: ## Print a development access token (SUBJECT, ROLE, TTL)
	@./scripts/make-jwt.sh "$(SUBJECT)" "$(ROLE)" "$(TTL)"

smoke: ## Read-only smoke test (API_URL, TOKEN)
	@./scripts/qa-smoke-test.sh

qa: ## End-to-end checks with in-memory storage
	@python3 scripts/run_e2e_qa.py --profile memory

qa-all: ## End-to-end checks, also against PostgreSQL and Redis (needs the dev-hot containers)
	@python3 scripts/run_e2e_qa.py --profile all

##@ Client SDKs (Fern)

sdk: ## Generate every SDK
	$(FERN) generate --local --group local

sdk-ts: ## Generate the TypeScript SDK
	$(FERN) generate --local --group ts

sdk-python: ## Generate the Python SDK
	$(FERN) generate --local --group python

sdk-go: ## Generate the Go SDK
	$(FERN) generate --local --group go

sdk-java: ## Generate the Java SDK
	$(FERN) generate --local --group java

sdk-rust: ## Generate the Rust SDK
	$(FERN) generate --local --group rust
