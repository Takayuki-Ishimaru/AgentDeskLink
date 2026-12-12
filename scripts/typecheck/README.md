# Node-free strict TypeScript checks

Run this command from the repository root.

```sh
cargo run --locked --manifest-path scripts/typecheck/Cargo.toml -- --project .
```

The launcher uses Rust `tsrs` with the full checkout `tsconfig.json`, including its strict checking and NodeNext module resolution. It stages project sources and verified npm declaration archives in a temporary directory. It uses `curl` for the HTTPS downloads and runs the checker with an empty `PATH`. The project needs no installed Node.js, npm, `node_modules` or `package-lock.json`.

`tsrs` is a pinned prerelease. Add `--reference` to also check the same project with the official native `tsc` release pinned by the lock file. The reference compiler is written in Go. It preserves the previous compiler's checks while validating the Rust checker's behavior on this project.

The checked source is the one file `tsconfig.json` includes: the shim `src/extension/shim.cts`, a CommonJS TypeScript file.

## Lock file

`scripts/typecheck/registry.lock.json` pins every archive the tool downloads, with its version, npm registry URL and SHA-512 integrity. The tool is built with this file and reads no other lock.

| Package | Use |
|---|---|
| `@types/node`, `@types/vscode`, `undici-types` | Declarations |
| `@tsrs/<host>` | The Rust checker for each of the six hosts |
| `typescript`, `@typescript/typescript-<host>` | The reference compiler for each host. The versions must be equal |

To change a version, copy `version`, `resolved` (`dist.tarball`) and `integrity` (`dist.integrity`) from `https://registry.npmjs.org/<package>/<version>`. The tool accepts only the registry URL that matches the package name and version, and it rejects an archive whose digest differs.
