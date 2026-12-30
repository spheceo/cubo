# Cubo task runner. `just` lists recipes.

# Run a development Cubo Core on :8764, beside the installed one on :8765.
dev:
    cargo run -p cubo-cli -- serve --no-open

# Stop a background `cubo persist` (does not run as part of `just dev`)
stop-persist:
    #!/usr/bin/env sh
    set -eu
    uid="$(id -u)"
    stopped=0
    if command -v launchctl >/dev/null 2>&1 && \
       launchctl print "gui/${uid}/com.spheceo.cubo" >/dev/null 2>&1; then
        echo "Stopping background Cubo (cubo persist) so this build can bind :8765."
        launchctl bootout "gui/${uid}/com.spheceo.cubo" >/dev/null 2>&1 || true
        stopped=1
    fi
    if command -v systemctl >/dev/null 2>&1 && \
       systemctl --user is-active --quiet cubo.service 2>/dev/null; then
        echo "Stopping background Cubo (cubo persist) so this build can bind :8765."
        systemctl --user stop cubo.service
        stopped=1
    fi
    if [ "$stopped" -eq 1 ]; then
        sleep 0.4
        echo "Run \`cubo persist\` when you want the background service back."
    fi

# Vite app at :4200
web:
    bun --filter '@cubo/web' dev

# Marketing site at :4300
site:
    bun --filter '@cubo/site' dev

# Vite app and marketing site together
apps:
    bun --filter '@cubo/web' --filter '@cubo/site' dev

# Typecheck every TypeScript package
typecheck:
    bun run --filter '*' typecheck

# Production build of the web app and marketing site
build:
    bun run --filter '*' build

# Compile the Rust workspace
check:
    cargo check

# Run the Rust workspace tests
test:
    cargo test

# Exercise the cache controls in Chrome against a simulated Core
test-cache-ui:
    bun --filter '@cubo/web' build
    node scripts/test-cache-ui.mjs

# Exercise Home with simulated metadata and a separate Core time zone
test-home-ui:
    bun --filter '@cubo/web' build
    node scripts/test-home-ui.mjs

# Exercise the built player against a real isolated Core and paced local peers.
test-playback-ui profile="all":
    bun --filter '@cubo/web' build
    node scripts/test-playback-ui.mjs {{quote(profile)}}

# Playback soak: real Core + local swarm + virtual player, several episodes
# back to back with seeks. Tune with CUBO_SOAK_SPEED,
# CUBO_SOAK_EPISODE_SECONDS, and CUBO_SOAK_BANDWIDTH (see soak_tests.rs).
soak:
    cargo test -p cubo-engine --release playback_soak -- --ignored --nocapture

# Unix storage regression with a local seeder, rolling reads and rewinds
soak-window:
    cargo test -p cubo-engine --release rolling_playback_window -- --ignored --nocapture

# Benchmark MKV and MP4 startup, resume and reopening after a Core restart
bench-startup:
    cargo test -p cubo-engine --release startup_bench -- --ignored --nocapture

# Benchmark a two-source race with Home prefetch and a slow local swarm
bench-source-race:
    cargo test -p cubo-engine --release source_race_bench -- --ignored --nocapture

# Cubo Player.app (macOS, Apple Silicon) in target/player
player-app:
    scripts/player-app.sh
