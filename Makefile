# Milestone 0 entry points. Everything here is a thin wrapper, so the real
# commands are easy to read and to run by hand.

SHIM := target/release/enclo-shim

.PHONY: all guest shim test m0 bench clean

all: guest shim

# The three guest disk images, in guest/out.
guest:
	./guest/build.sh

# The host binary. macOS only lets a signed binary with the hypervisor
# entitlement create a VM, and linking drops the signature, so sign each time.
shim:
	cargo build --release -p enclo-shim
ifeq ($(shell uname -s),Darwin)
	./scripts/sign-macos.sh $(SHIM)
endif

test:
	cargo test --workspace

# The milestone 0 exit test.
m0: guest shim
	./scripts/m0-exit-test.sh

# The measurements recorded in docs/design.
bench: guest shim
	./scripts/m0-bench.py boot
	./scripts/m0-bench.py net

clean:
	cargo clean
	rm -rf guest/out
