#!/usr/bin/env bash
##
## `scripts/settings.sh`: Contains any optional, per-repo script settings/
## customizations.
##

settings::pre_release() {
  ##
  ## Sets the version every crate inherits, `[workspace.package]`'s in the root
  ## Cargo.toml, rewriting only that line, and has Cargo.lock follow.
  ##
  base::log_info 'Updating the workspace version in Cargo.toml...'
  if ! awk -v version="${_arg__new_version}" '
    /^\[/ { section = $0 }
    section == "[workspace.package]" && /^version = "[^"]*"$/ {
      $0 = "version = \"" version "\""
      found += 1
    }
    { print }
    END { exit found != 1 }
  ' Cargo.toml > Cargo.toml.new; then
    rm -f Cargo.toml.new
    base::abort 'Failed to find the workspace version in Cargo.toml.'
  fi
  mv Cargo.toml.new Cargo.toml
  cargo update --workspace
  git add Cargo.toml Cargo.lock
}

settings::post_release() {
  ## Semver marks a prerelease with a `-` before any `+` build metadata.
  if [[ "${_arg__new_version%%+*}" == *-* ]]; then
    base::log_info 'Leaving the latest branch alone for prerelease %s.' "${_arg__new_version}"
  else
    base::log_info "Fast-forwarding the latest branch..."
    git fetch . HEAD:latest
    if ((_arg__push == 1)); then
      git push origin latest
    fi
  fi
}
