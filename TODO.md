# TODO

## `agent-accounts`

1. Move the `agent-accounts` service to the `homestack-manifests` repository.
2. Migrate the runtime image from Alpine (`musl`) to `debian:slim` (`glibc`) so `antigravity-cli` `1.6.4+` (`agy_cli_linux_x64.tar.gz`) can run natively instead of staying pinned on `1.6.1`.
   - Recent `google-antigravity/antigravity-cli` releases (`1.5.30` through `1.6.4`) no longer publish `agy_cli_linux_x64_musl.tar.gz`.
   - `agy_cli_linux_x64.tar.gz` in `1.6.4` is dynamically linked against `/lib64/ld-linux-x86-64.so.2` (`glibc`).
   - Do this alongside the existing setup without modifying the old code; once the new deployment works, remove the old setup.
