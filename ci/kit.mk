# The make targets of every repository, by `include ci/kit.mk` in the Makefile. Managed by the CI kit: never edit it here.
# This repository's own targets have other names. CI runs one of them too when ci/repo.toml names it: [local] check.
.DEFAULT_GOAL := help
override KIT := sh ci/kit.sh

# -i would turn a failed gate into exit 0; -p prints the environment (the spellings of GNU make 3.81 and 4.x).
kit_sw = $(foreach w,$(firstword $(MAKEFLAGS)),$(if $(or $(findstring =,$(w)),$(filter --% -j% -l% -O% -I%,$(w))),,$(w))) $(filter-out --% -j% -l% -O% -I%,$(filter -%,$(MAKEFLAGS)))
ifneq ($(or $(findstring i,$(kit_sw)),$(findstring p,$(kit_sw))),)
$(error refusing make -i and make -p)
endif
# A value counts only when somebody typed it on the command line, and it reaches the program unexpanded.
kit_typed = $(if $(filter command line,$(origin $(1))),$(value $(1)))

.PHONY: help check check-fast kit-check kit-audit kit-sync kit-pins update allow

help: ## Show the targets
	@grep -hE '^[a-zA-Z0-9_-]+:.*## ' $(MAKEFILE_LIST) | awk -F':.*## ' '{printf "  %-16s %s\n", $$1, $$2}'
check: ## Everything that the CI gate runs, with the same commands
	@$(KIT) run all
check-fast: ## The part that needs no network (not all of CI). It compiles the packages without checking them
	@$(KIT) run fast
kit-check: ## Only the kit: files unchanged, every lockfile declared, settings at the kit's minimum
	@$(KIT) check
kit-audit: ## The daily check, with its whole text (GitHub shows a short form of it when the repository is public)
	@$(KIT) audit
kit-sync: ## Take the newest signed release of the kit from its clone KIT_SOURCE (changes files, commits nothing)
	@$(KIT) sync
kit-pins: ## Write the kit's version of each action into this repository's own workflows
	@$(KIT) pins
update: ## Move packages to the newest version that is at least 7 days old; ONLY=FOLDER: a folder with audit_only; ONLY=npm:NAME@1.2.3: one package
	@$(KIT) update $(if $(call kit_typed,ONLY),"$$KIT_ONLY")
update: export KIT_ONLY := $(call kit_typed,ONLY)
allow: ## One exception with an end date: make allow FRESH=NAME@VERSION REASON="why" (or VULNERABLE=NAME@VERSION)
	@$(KIT) allow
allow: export KIT_FRESH := $(call kit_typed,FRESH)
allow: export KIT_VULNERABLE := $(call kit_typed,VULNERABLE)
allow: export KIT_REASON := $(call kit_typed,REASON)
