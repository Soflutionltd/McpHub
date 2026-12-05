INSTALL_DIR := $(HOME)/.local/bin
BIN := $(INSTALL_DIR)/McpHub
# Le binaire est copie et signe a cote, puis renomme par-dessus l'ancien : ecraser sur place
# un binaire en cours d'execution fait tuer le daemon par macOS (signature invalide), et
# launchd attend alors ~10 s avant de le relancer.
BIN_NEW := $(BIN).new
LAUNCHD_SERVICE := gui/$(shell id -u)/com.soflution.mcphub
# Signature stable (Developer ID) : macOS garde les autorisations (TCC) d'une version a l'autre.
# Sans certificat, signature ad hoc (macOS redemandera les acces apres chaque mise a jour).
SIGN_ID ?= $(shell security find-identity -v -p codesigning 2>/dev/null | grep -m1 "Developer ID Application" | sed -E 's/.*"(.*)"/\1/')

.PHONY: build install dev test clean

build:
	cargo build --release

install: build
	@mkdir -p $(INSTALL_DIR)
	cp target/release/McpHub $(BIN_NEW)
	@if [ -n "$(SIGN_ID)" ]; then \
		codesign --force --sign "$(SIGN_ID)" --identifier com.soflution.mcphub --options runtime --timestamp $(BIN_NEW); \
	else \
		codesign --force --sign - --identifier com.soflution.mcphub $(BIN_NEW); \
	fi
	mv -f $(BIN_NEW) $(BIN)
	@# The daemon restarts through launchd only: no process is killed by name. Agents keep the
	@# client they started until their next conversation, which then runs the new binary.
	@if launchctl print $(LAUNCHD_SERVICE) >/dev/null 2>&1; then \
		launchctl kickstart -k $(LAUNCHD_SERVICE); \
	else \
		echo "! The daemon is not a launchd service: run \`$(BIN) install\` to start it at login."; \
	fi
	@echo ""
	@echo "✓ Installed: $(BIN)"
	@$(BIN) version

dev: install
	@echo "Reload Cursor to pick up changes."

test:
	cargo test --release

clean:
	cargo clean
