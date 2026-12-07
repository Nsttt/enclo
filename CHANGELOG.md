# Changelog

## 0.8.0 (2026-12-07)

## What's Changed
* feat(website): add an "Onboard your agent" button and agent setup guide by @Nsttt in https://github.com/Nsttt/enclo/pull/18


**Full Changelog**: https://github.com/Nsttt/enclo/compare/v0.7.0...v0.8.0

## 0.7.0 (2026-12-05)

## What's Changed
* feat(website): show a preview card when the site is linked by @Nsttt in https://github.com/Nsttt/enclo/pull/15
* feat(deploy): deploy to Linux, macOS and Windows hosts from any of them by @Nsttt in https://github.com/Nsttt/enclo/pull/16
* docs(website): rewrite docs to be customer-facing and current by @Nsttt in https://github.com/Nsttt/enclo/pull/17


**Full Changelog**: https://github.com/Nsttt/enclo/compare/v0.6.0...v0.7.0

## [0.6.0](https://github.com/Nsttt/enclo/compare/v0.5.1...v0.6.0) (2026-12-04)


### Features

* **guest:** ship nvm so agents can switch Node.js versions ([2938450](https://github.com/Nsttt/enclo/commit/2938450379e53a5733f31911c5e193c5e9dba02d))
* **install:** install enclo with one command on macOS, Linux and Windows ([512bfcd](https://github.com/Nsttt/enclo/commit/512bfcda392839a8233da6c80737c7a25b3f61c9))
* **mcp:** run with bash, state the CPU, and name sandboxes for reuse ([e0582f2](https://github.com/Nsttt/enclo/commit/e0582f20d86fa3094a8d0b786deea07fb99dd471))
* **tar:** pack a tree under a prefix of the archive ([0176ac5](https://github.com/Nsttt/enclo/commit/0176ac51943a5a35ce0c33b1c6262548be3b6f36))
* **website:** show the install command for the visitor's system ([a6a9c3e](https://github.com/Nsttt/enclo/commit/a6a9c3eb19957778b77b15d43e51ae53637c19f6))


### Fixes

* **push:** send a git worktree's repository in place of its gitfile ([7489c3f](https://github.com/Nsttt/enclo/commit/7489c3f3181815350c3038e45be9b3977f9d77cf))


### Documentation

* drop the third-party docs reference from PRODUCT.md ([#13](https://github.com/Nsttt/enclo/issues/13)) ([14e2a98](https://github.com/Nsttt/enclo/commit/14e2a98a3413340fb93f22133db94238dee387dd))
* install with the one-line scripts ([faecfdd](https://github.com/Nsttt/enclo/commit/faecfdd73b1135c971ee95293a08c867711a1953))

## [0.5.1](https://github.com/Nsttt/enclo/compare/v0.5.0...v0.5.1) (2026-12-03)


### Fixes

* **agent:** collapse nested ifs into let-chains for clippy 1.100 ([42ba492](https://github.com/Nsttt/enclo/commit/42ba49265ad838eb17431e331770fe9891cdb6ec))
* **ci:** check every text file out with LF, not just patches ([c5384d4](https://github.com/Nsttt/enclo/commit/c5384d42830614dfd15325b0fa4a672332ef7337))
* **ci:** check patches out with LF so git apply works on Windows ([f07b0d5](https://github.com/Nsttt/enclo/commit/f07b0d599a39a9935429b9aaeac42de3a040d8c1))

## [0.5.0](https://github.com/Nsttt/enclo/compare/v0.4.0...v0.5.0) (2026-12-03)


### Features

* **daemon:** run enclo, its daemon and the MCP server on Windows ([9b219f5](https://github.com/Nsttt/enclo/commit/9b219f5154b0fc9f54c8f9753ca637f4e49d31a4))
* **shim:** run sandboxes natively on Windows ([b9db6a6](https://github.com/Nsttt/enclo/commit/b9db6a685ad94ffb7471c5b88510c4907e550f0d))
* **vmm:** build enclo-vmm against libkrun's Windows API ([88716de](https://github.com/Nsttt/enclo/commit/88716deb34193e78c18c6539aa77981659db7e4a))


### Fixes

* **website:** give wrangler preview the block it needs ([b18949c](https://github.com/Nsttt/enclo/commit/b18949c4176d89cf32bbe1ae496bb2530231ff5e))


### Build

* **release:** build the Windows release, and test it in CI ([d9a6bef](https://github.com/Nsttt/enclo/commit/d9a6bef7c6bce8b0a23551a8c3a88d7fb15f4d63))
* **vmm:** build the VMM for Windows from pinned sources ([fc1da5a](https://github.com/Nsttt/enclo/commit/fc1da5a03171f6868f27255ce45c828cd54651fe))


### Documentation

* install 0.4.0, and say where it ran ([510ee0e](https://github.com/Nsttt/enclo/commit/510ee0ee13df08cc7ce8397fc2c8dc611c65ac98))
* native Windows hosts (D43) ([5986c68](https://github.com/Nsttt/enclo/commit/5986c68eea6ee837da80c40eba2fb2071ac4ba39))

## Changelog

release-please writes the entries here from the Conventional Commits since
each release. The releases before 0.5.0 are described on their GitHub
release pages: https://github.com/Nsttt/enclo/releases
