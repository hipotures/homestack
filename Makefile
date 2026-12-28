.PHONY: install install-local clean

install:
	git pull --ff-only
	$(MAKE) install-local

install-local:
	cargo build --locked --release -p hs-cli --bin homestack
	install -Dm755 target/release/homestack "$$HOME/.local/bin/homestack"
	cargo clean
	@echo "Installed $$HOME/.local/bin/homestack"

clean:
	cargo clean
