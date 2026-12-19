INSTALL_DIR := $(HOME)/.local/bin
BIN := $(INSTALL_DIR)/McpHub
LAUNCHD_SERVICE := gui/$(shell id -u)/com.soflution.mcphub

.PHONY: build install-bin install dev test clean

ifeq ($(shell uname -s),Darwin)
build:
	python3 scripts/build_macos.py

install-bin:
	python3 scripts/build_macos.py --install-dir "$(INSTALL_DIR)"
else
build:
	cargo build --release --locked

install-bin:
	@echo "Use cargo build --release --locked on this platform." >&2
	@exit 1
endif

install: install-bin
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
