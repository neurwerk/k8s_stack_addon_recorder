SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c
.DEFAULT_GOAL := check
TOOLING ?= uv run --locked --project tooling
CHART := charts/neurwerk-record
VALUES := tests/validation/helm-values.yaml

.PHONY: check tooling-check tooling-build backend-build
tooling-check:
	uv lock --check --project tooling
	$(TOOLING) ruff check --config tooling/pyproject.toml tooling/src
	$(TOOLING) ruff format --check --config tooling/pyproject.toml tooling/src
	$(TOOLING) ty check --project tooling tooling/src

tooling-build:
	@test -n "$(VERSION)" -a -n "$(REVISION)" || { echo 'Set VERSION and REVISION'; exit 1; }
	docker build --build-arg VERSION="$(VERSION)" --build-arg REVISION="$(REVISION)" -t ghcr.io/neurwerk/k8s-stack-addon-neurwerk-record-tooling:$(VERSION) tooling

backend-build:
	@test -n "$(VERSION)" || { echo 'Set VERSION'; exit 1; }
	docker build -f app/backend/Dockerfile -t ghcr.io/neurwerk/k8s-stack-addon-recorder-backend:$(VERSION) app

check: tooling-check
	@test -n "$(BASE_REPO)" || { echo 'Set BASE_REPO to the selected Base checkout'; exit 1; }
	$(TOOLING) addon-check "$(CURDIR)" --base "$(BASE_REPO)"
	@packages="$$($(TOOLING) python -m neurwerk_record_tooling.cli "$(CURDIR)")"; \
	for package in $$packages; do kustomize build "$$package" | kubeconform -strict -summary -ignore-missing-schemas; done
	helm lint --strict $(CHART) -f $(VALUES)
	helm lint --strict $(CHART)/identity -f $(VALUES)
	helm template recorder-settings $(CHART)/identity -n auth-keycloak -f $(VALUES) | kubeconform -strict -summary
	@for enabled in false true; do helm template neurwerk-record $(CHART) -n neurwerk-record -f $(VALUES) --set neurwerkRecord.downloads.enabled=$$enabled | kubeconform -strict -summary -ignore-missing-schemas; done
	cargo check --locked --manifest-path app/backend/Cargo.toml
