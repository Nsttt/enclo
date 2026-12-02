# Entry points for building, testing and installing. Everything here is a
# thin wrapper, so the real commands are easy to read and to run by hand.

SHIM := target/release/enclo-shim

# Where `make install` puts the `enclo` command, the shim and the guest
# images. Sandboxes live here too, and no target removes those.
#
# An ENCLO_HOME that is set but empty means the default, as it does to
# scripts/install.sh and to `enclo` itself. `?=` would keep the empty value,
# and `make uninstall` would then be aimed at /dist and /bin. `override`
# makes this hold for `make ENCLO_HOME=` on the command line as well.
override ENCLO_HOME := $(or $(ENCLO_HOME),$(HOME)/.enclo)

# Stops a recipe that is about to install into, or remove from, a directory
# that cannot be enclo's own: the root, which is also what an unset HOME
# makes of the default.
check_home = $(if $(filter / // /.enclo,$(ENCLO_HOME)),$(error ENCLO_HOME is "$(ENCLO_HOME)", which cannot be enclo's own directory. Set ENCLO_HOME to the directory to install in, such as ~/.enclo))

.PHONY: all guest vmm shim cli test m0 bench install uninstall smoke e2e clean

all: guest shim cli

# The guest disk images, in guest/out.
guest:
	./guest/build.sh

# libkrun 2 and libkrunfw 6, in guest/out/vmm, which the shim links. A
# second run only checks them.
vmm:
	./scripts/build-vmm.sh

# The host binary. macOS only lets a signed binary with the hypervisor
# entitlement create a VM, and linking drops the signature, so sign each time.
shim: vmm
	cargo build --release -p enclo-shim
ifeq ($(shell uname -s),Darwin)
	./scripts/sign-macos.sh $(SHIM)
endif

# The `enclo` command.
cli:
	cargo build --release -p enclo-cli

test:
	cargo test --workspace

# The milestone 0 exit test.
m0: guest shim
	./scripts/m0-exit-test.sh

# The measurements recorded in docs/design.
bench: guest shim
	./scripts/m0-bench.py boot
	./scripts/m0-bench.py net

# Builds everything and installs it under ENCLO_HOME. Safe to run again.
install: guest shim cli
	$(check_home)
	ENCLO_HOME="$(ENCLO_HOME)" ./scripts/install.sh

# Removes what `make install` wrote and nothing else: the `enclo` command
# and the dist. Whatever else is in the bin directory stays, and so does the
# directory unless that leaves it empty. Sandboxes that are up are stopped
# first, while the command that stops them is still there: a VM keeps
# running from the files it was started with. Then the daemon of the home,
# which that started if none ran, is asked to exit.
uninstall:
	$(check_home)
	@if [ -x "$(ENCLO_HOME)/bin/enclo" ]; then ENCLO_HOME="$(ENCLO_HOME)" "$(ENCLO_HOME)/bin/enclo" stop --all || true; fi
	@pkill -TERM -f "enclo daemon --home $(ENCLO_HOME)$$" || true
	rm -f "$(ENCLO_HOME)/bin/enclo" "$(ENCLO_HOME)/bin/enclo.new"
	@if [ -d "$(ENCLO_HOME)/bin" ]; then rmdir "$(ENCLO_HOME)/bin" 2>/dev/null || echo "$(ENCLO_HOME)/bin holds other things and was kept."; fi
	rm -rf "$(ENCLO_HOME)/dist"
	@echo "Removed $(ENCLO_HOME)/bin/enclo and $(ENCLO_HOME)/dist."
	@echo "Sandboxes in $(ENCLO_HOME)/sandboxes were left alone. Remove them with"
	@echo "\`enclo rm --all\` before uninstalling, or delete that directory by hand."

# A smoke test of the serving supervisor on a real VM, driven through its
# control socket. It runs first in `make e2e`, and takes about fifteen
# seconds.
smoke: guest shim
	./scripts/serve-smoke.sh

# End to end tests of the `enclo` command and of its MCP server. They install
# into a temporary ENCLO_HOME and boot real VMs, so they need a machine that
# can, and a network. The MCP suite needs python3. On an M1 Max the smoke test
# and both suites took 207 s together, some of it one command that has to
# outlast the MCP server's 45 second wait. Each suite stops every VM of the
# homes it made and ends by checking that no process of them is left.
# Both time one command first and size their waits from it. On a host that
# boots slowly, which `enclo doctor` says of it, they take half an hour, and
# `ENCLO_MEMORY_MIB=1024 make e2e` takes five minutes.
e2e: guest shim cli
	./scripts/serve-smoke.sh
	./scripts/e2e-cli.sh
	./scripts/e2e-mcp.py

clean:
	cargo clean
	rm -rf guest/out
