# Changelog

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
