.PHONY: check app soak

APP := target/Ghostinshell.app

check:
	cargo fmt --check
	cargo clippy --workspace --all-targets -- -D warnings
	cargo test --workspace

app:
	cargo build --release -p ghostinshell -p gisd -p gis
	rm -rf $(APP)
	mkdir -p $(APP)/Contents/MacOS
	cp crates/ghostinshell/macos/Info.plist $(APP)/Contents/Info.plist
	cp target/release/ghostinshell target/release/gisd target/release/gis $(APP)/Contents/MacOS/

soak: app
	cargo test -p gisd --test soak -- --ignored --nocapture
