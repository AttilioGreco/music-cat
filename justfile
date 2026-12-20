set shell := ["fish", "-c"]

# mostra i comandi disponibili
default:
    @just --list --unsorted

# avvia la scansione della libreria
dev:
    cargo run -p mcatd

# avvia il client grafico
gui:
    cargo run -p mcat-gui

# compila tutto il workspace
build:
    cargo build --workspace

# compila tutto il workspace in release
build-release:
    cargo build --workspace --release

# esegue tutti i test
test:
    cargo test --workspace

# controlla la compilazione
check:
    cargo check --workspace

# formatta tutto il codice Rust
fmt:
    cargo fmt --all

# esegue Clippy su tutto il workspace
lint:
    cargo clippy --workspace -- -D warnings

# controlla la formattazione prima del commit
pre-commit:
    cargo fmt --all --check

# installa l'hook Git per il controllo prima del commit
hooks:
    printf '#!/bin/sh\nexec just pre-commit\n' > .git/hooks/pre-commit
    chmod +x .git/hooks/pre-commit

# installa i binari e abilita il servizio utente
install: build-release
    systemctl --user stop mcatd; or true
    mkdir -p ~/.local/bin ~/.local/share/applications ~/.config/music-cat ~/.config/systemd/user
    # install replaces the file instead of writing into it: works while the GUI is open
    install -m755 target/release/mcatd target/release/mcat-gui target/release/mcat ~/.local/bin/
    cp deploy/mcat-gui.desktop ~/.local/share/applications/
    install -Dm644 crates/mcat-gui/icons/128x128@2x.png ~/.local/share/icons/hicolor/256x256/apps/mcat-gui.png
    test -e ~/.config/music-cat/config.toml; or cp -n deploy/config.toml.example ~/.config/music-cat/config.toml
    cp deploy/mcatd.service ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now mcatd

# pubblica una versione: just release 0.2.0
release version:
    scripts/release.sh {{version}}
