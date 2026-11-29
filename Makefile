# Makefile del port Rust de wl_shimeji.
#
# Equivale al Makefile del proyecto C: compila los binarios del workspace y los
# instala. No genera protocolos ni objetos C: `wayland-protocols` los resuelve
# Cargo. El prefijo por defecto es ~/.local para no necesitar root, como se ha
# estado instalando en este entorno; se puede cambiar con PREFIX o DESTDIR.

override SRCDIR := crates
override BUILDDIR := target
override PROFILE ?= release
override CARGO ?= cargo

PREFIX ?= $(HOME)/.local
DESTDIR ?=

# OFFLINE=1 añade --offline (útil cuando el cargo registry no tiene red).
override CARGO_FLAGS ?=
ifeq ($(OFFLINE),1)
override CARGO_FLAGS += --offline
endif

override RELEASE_FLAG := $(if $(filter release,$(PROFILE)),--release,)
override PROFILE_DIR := $(BUILDDIR)/$(PROFILE)
override TARGET := $(PROFILE_DIR)/shimeji-overlayd
override CTL := $(PROFILE_DIR)/shimejictl
override KWIN := $(PROFILE_DIR)/kwinsupport
override BINARIES := $(TARGET) $(CTL) $(KWIN)

override SOURCES := \
	Cargo.toml \
	Cargo.lock \
	$(shell find $(SRCDIR) -type f \( -name '*.rs' -o -name 'Cargo.toml' \) -print)

override STAMP := $(BUILDDIR)/.cargo-build-$(PROFILE)

# Un único sello evita lanzar Cargo varias veces con -j.
$(STAMP): $(SOURCES)
	$(CARGO) build --workspace $(RELEASE_FLAG) $(CARGO_FLAGS)
	@touch $@

# Si el sello está al día pero falta un binario, se fuerza una reconstrucción.
$(BINARIES): $(STAMP)
	@test -x $@ || { rm -f $(STAMP); $(MAKE) PROFILE=$(PROFILE) $(STAMP); }

.PHONY: all debug test check fmt clippy build-plugins install-plugins clean cklean install
all: $(BINARIES)

debug:
	$(MAKE) PROFILE=debug all

test:
	$(CARGO) test --workspace $(CARGO_FLAGS)

check:
	$(CARGO) check --workspace $(CARGO_FLAGS)

fmt:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --workspace --all-targets $(CARGO_FLAGS) -- -D warnings

# El plugin KWin ya no es un *.so cargado por el daemon: es el binario
# `kwinsupport`, que expone el mismo servicio D-Bus.
build-plugins: $(KWIN)

clean cklean:
	$(CARGO) clean
	@-rm -f $(BUILDDIR)/.cargo-build-release $(BUILDDIR)/.cargo-build-debug

install: all
	install -d $(DESTDIR)$(PREFIX)/bin/
	install -m755 $(TARGET) $(DESTDIR)$(PREFIX)/bin/shimeji-overlayd
	install -m755 $(CTL) $(DESTDIR)$(PREFIX)/bin/shimejictl
	install -m755 $(KWIN) $(DESTDIR)$(PREFIX)/bin/kwinsupport
	@if [ -d systemd ]; then \
		install -d $(DESTDIR)$(PREFIX)/share/systemd/user/; \
		install -m644 systemd/*.service systemd/*.socket \
			$(DESTDIR)$(PREFIX)/share/systemd/user/; \
	fi

install-plugins: build-plugins
	install -d $(DESTDIR)$(PREFIX)/lib/wl_shimeji/
	install -m755 $(KWIN) $(DESTDIR)$(PREFIX)/lib/wl_shimeji/kwinsupport

.DEFAULT_GOAL := all
