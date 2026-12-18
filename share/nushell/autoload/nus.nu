# Uses nusage's activation as `config.nu` would; `[dotfiles.nus-activate]` and
# `[dotfiles.nus-activate-use]` in `mise.toml` link both into place.
use ($nu.default-config-dir | path join nus.nu)
