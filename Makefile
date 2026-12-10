# Build, check, install and package Agent Hub.
#
#   make dev ARGS=path/to/project      run, and rebuild and restart on every saved change (needs watchexec)
#   make hot ARGS=path/to/project      run, and hot-patch saved changes into it, keeping its state (needs dx)
#   make screenshot NAME=x ARGS=…      run the built app on a headless display and screenshot it
#   make screenshot NAME=x INPUT=steps  ... driving it first with clicks, keys and typing (scripts/interact.py)
#   make check-ui [STEPS=file…]        click through the app headless (scripts/steps/, scripts/check-ui.sh);
#                                      JOBS=n runs at a time, half the CPUs (up to 6) by default
#   make check                         format, lint, test, validate data files and release notes,
#                                      and reject conflict markers
#   make licenses                      regenerate the bundled third-party notices
#   make check-cross                   compile-check installed Windows and macOS targets
#   make install PREFIX=~/.local       install for the current user (shows up in app search)
#   sudo make install                  install system-wide into /usr/local
#   make rpm / make deb                build a Fedora / Ubuntu package
#   make appimage                      build a Linux x86-64 AppImage on the host
#   make install-appimage / uninstall-appimage   install or remove the AppImage for the current user

APP_ID   := io.github.ralphnajm.AgentHub
PROGRAM  := agent-hub
# What the app was installed as before it was Agent Hub; install removes it.
OLD_APP_ID := io.github.ralphnajm.AgentReview
OLD_BIN    := agent-review
PREFIX   ?= /usr/local
DESTDIR  ?=
CARGO    ?= cargo
CARGO_ABOUT_VERSION := 0.9.3

BINDIR   := $(DESTDIR)$(PREFIX)/bin
DATADIR  := $(DESTDIR)$(PREFIX)/share

# Checks and tests never reach the desktop's display.
NO_DISPLAY := env -u DISPLAY -u WAYLAND_DISPLAY
APPIMAGE := target/AgentHub-$(shell scripts/version.sh)-x86_64.AppImage

# make run, dev and hot show the app on the desktop: they're for the user, never a coding
# agent (whose shells set CLAUDECODE or ORCA_AGENT_SESSION_ID). Agents use make screenshot.
define owner_only
	@if [ -n "$$CLAUDECODE$$ORCA_AGENT_SESSION_ID" ]; then \
		echo "make $@ opens the app on the desktop; agents use make screenshot (headless)."; exit 1; \
	fi
endef

.PHONY: all build release run dev hot screenshot check-ui test fmt fmt-check lint validate check-conflict-markers check-version install-cargo-about licenses check-licenses check check-cross install uninstall rpm deb appimage install-appimage uninstall-appimage clean

all: release

build:
	$(CARGO) build

release:
	$(CARGO) build --release --locked

run:
	$(owner_only)
	$(CARGO) run -- $(ARGS)

# Rebuild and restart the app whenever a source file is saved.
dev:
	$(owner_only)
	@command -v watchexec > /dev/null || { echo "make dev needs watchexec: cargo install --locked watchexec-cli"; exit 1; }
	watchexec --restart --watch src --watch crates --watch themes --watch Cargo.toml --exts rs,toml,json -- $(CARGO) run -- $(ARGS)

# Patch saved changes into the running app without restarting it (Dioxus' subsecond, which GPUI
# supports). Changes to a struct's fields, or to main, still need a restart.
hot:
	$(owner_only)
	@command -v dx > /dev/null || { echo "make hot needs the Dioxus CLI: cargo install --locked dioxus-cli"; exit 1; }
	dx serve --hot-patch --features hot-reload --args "$(ARGS)"

# Run the built app on a private headless display, never the desktop's, screenshot it into
# target/headless/$(NAME).png and stop it. Build it first.
NAME ?= app
screenshot:
	scripts/screenshot.sh $(NAME) $(ARGS)

# Click through the app headless (scripts/check-ui.sh): every steps file under scripts/steps/,
# on a private Xvfb, against a fresh fixture and a recorded stand-in for Claude Code. Build it
# first. STEPS=file… selects files, JOBS=n sets the number of concurrent runs.
check-ui:
	scripts/check-ui.sh $(STEPS)

test:
	$(NO_DISPLAY) $(CARGO) test --workspace --locked

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all --check

lint:
	$(NO_DISPLAY) $(CARGO) clippy --workspace --all-targets --locked -- -D warnings

validate:
	desktop-file-validate data/$(APP_ID).desktop
	appstreamcli validate --no-net data/$(APP_ID).metainfo.xml

# No tracked file may keep conflict markers from a merge or rebase.
check-conflict-markers:
	scripts/check-conflict-markers.sh

# The current version must have CHANGELOG.md notes and an AppStream <release> entry.
check-version:
	scripts/check-version.sh

install-cargo-about:
	$(CARGO) install --locked cargo-about --features cli --version $(CARGO_ABOUT_VERSION)

licenses:
	scripts/licenses.sh $(CARGO_ABOUT_VERSION)

check-licenses:
	scripts/licenses.sh $(CARGO_ABOUT_VERSION) --check

check: check-conflict-markers check-licenses fmt-check lint test validate check-version

check-cross:
	@set -e; \
	if ! command -v rustup >/dev/null; then \
		echo "Skipping cross checks (rustup unavailable)"; exit 0; \
	fi; \
	installed=$$(rustup target list --installed); \
	for target in x86_64-pc-windows-gnu x86_64-apple-darwin aarch64-apple-darwin; do \
		if ! echo "$$installed" | grep -Fxq "$$target"; then \
			echo "Skipping $$target (Rust target not installed)"; \
		elif [ "$$target" = x86_64-pc-windows-gnu ] && ! command -v x86_64-w64-mingw32-gcc >/dev/null; then \
			echo "Skipping $$target (MinGW tools not on PATH)"; \
		elif [ "$$target" = x86_64-pc-windows-gnu ]; then \
			$(NO_DISPLAY) $(CARGO) clippy --workspace --all-targets --locked --target "$$target" -- -D warnings; \
		elif ! xcrun --sdk macosx --find metal >/dev/null 2>&1 || ! xcrun --sdk macosx --find metallib >/dev/null 2>&1; then \
			echo "Skipping $$target (GPUI needs the macOS SDK and Xcode Metal tools)"; \
		else \
			$(NO_DISPLAY) $(CARGO) check --workspace --all-targets --locked --target "$$target"; \
		fi; \
	done

install: release
	install -Dm755 $(or $(CARGO_TARGET_DIR),target)/release/$(PROGRAM) $(BINDIR)/$(PROGRAM)
	install -Dm644 data/$(APP_ID).desktop $(DATADIR)/applications/$(APP_ID).desktop
	install -Dm644 data/$(APP_ID).metainfo.xml $(DATADIR)/metainfo/$(APP_ID).metainfo.xml
	install -Dm644 data/icons/hicolor/scalable/apps/$(APP_ID).svg $(DATADIR)/icons/hicolor/scalable/apps/$(APP_ID).svg
	install -Dm644 data/icons/hicolor/symbolic/apps/$(APP_ID)-symbolic.svg $(DATADIR)/icons/hicolor/symbolic/apps/$(APP_ID)-symbolic.svg
	install -Dm644 LICENSE $(DATADIR)/doc/$(PROGRAM)/LICENSE
	install -Dm644 THIRD-PARTY-NOTICES.md $(DATADIR)/doc/$(PROGRAM)/THIRD-PARTY-NOTICES.md
	$(MAKE) --no-print-directory uninstall APP_ID=$(OLD_APP_ID) PROGRAM=$(OLD_BIN)
	@if [ -z "$(DESTDIR)" ]; then \
		gtk-update-icon-cache -qtf $(DATADIR)/icons/hicolor 2>/dev/null || true; \
		update-desktop-database -q $(DATADIR)/applications 2>/dev/null || true; \
	fi

uninstall:
	rm -f $(BINDIR)/$(PROGRAM)
	rm -f $(DATADIR)/applications/$(APP_ID).desktop
	rm -f $(DATADIR)/metainfo/$(APP_ID).metainfo.xml
	rm -f $(DATADIR)/icons/hicolor/scalable/apps/$(APP_ID).svg
	rm -f $(DATADIR)/icons/hicolor/symbolic/apps/$(APP_ID)-symbolic.svg
	rm -f $(DATADIR)/doc/$(PROGRAM)/LICENSE $(DATADIR)/doc/$(PROGRAM)/THIRD-PARTY-NOTICES.md
	rmdir $(DATADIR)/doc/$(PROGRAM) 2>/dev/null || true

# Requires `cargo install cargo-generate-rpm`.
# RPM versions can't contain '-': a pre-release (1.0.0-alpha.1) becomes 1.0.0~alpha.1,
# which RPM sorts before 1.0.0.
rpm: release
	$(CARGO) generate-rpm --set-metadata 'version = "$(shell scripts/version.sh | tr - '~')"'

# Requires `cargo install cargo-deb`.
deb: release
	$(CARGO) deb --no-build

appimage:
	$(NO_DISPLAY) scripts/build-appimage.sh "$(CARGO)" "$(APPIMAGE)"

install-appimage:
	scripts/install-appimage.sh install "$(APPIMAGE)"

uninstall-appimage:
	scripts/install-appimage.sh uninstall

clean:
	$(CARGO) clean
