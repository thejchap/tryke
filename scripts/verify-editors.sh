#!/usr/bin/env bash
# Runs both editor plugins' end-to-end tests, in real Neovim and real VS Code,
# against tryke built from this checkout.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

# The default is where Amp orbs check the plugins out.
plugins_dir="${1:-../repos}"
for plugin in neotest-tryke tryke-vscode; do
    if [[ ! -d "$plugins_dir/$plugin" ]]; then
        echo "Error: $plugins_dir/$plugin not found"
        echo "Usage: verify-editors.sh [directory containing neotest-tryke and tryke-vscode]"
        exit 1
    fi
done

uv run --locked cargo build
export TRYKE_COMMAND="$PWD/target/debug/tryke"
export TRYKE_PYTHON="$PWD/.venv/bin/python"

vscode_e2e() {
    # VS Code needs a display, which CI and orbs do not have.
    if command -v xvfb-run >/dev/null; then
        xvfb-run -a npm run test:e2e
    else
        npm run test:e2e
    fi
}

failed=()
echo "==> neotest-tryke $(git -C "$plugins_dir/neotest-tryke" rev-parse --short HEAD)"
(cd "$plugins_dir/neotest-tryke" && make e2e) || failed+=(neotest-tryke)
echo "==> tryke-vscode $(git -C "$plugins_dir/tryke-vscode" rev-parse --short HEAD)"
(cd "$plugins_dir/tryke-vscode" && vscode_e2e) || failed+=(tryke-vscode)

if ((${#failed[@]})); then
    echo "Editor tests failed: ${failed[*]}"
    exit 1
fi
echo "Editor tests passed"
