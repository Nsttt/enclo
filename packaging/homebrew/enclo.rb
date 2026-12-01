# The cask in Nsttt/homebrew-enclo, for a release built by
# scripts/release.sh. Copy it to Casks/enclo.rb in the tap and set version
# and sha256 to what the release printed. docs/releasing.md has the steps.
#
# The release is self-contained, so the cask depends on no formula and
# builds nothing: the VMM, the guest kernel library, the images and the
# disk template are all in the tarball. On first use `enclo` copies its
# runtime to ~/.enclo/dist/<version>/ and checks it against the signed
# manifest, so `brew upgrade` never removes a file a running sandbox uses.

cask "enclo" do
  version "0.0.0"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"

  url "https://github.com/Nsttt/homebrew-enclo/releases/download/v#{version}/enclo-#{version}-darwin-arm64.tar.gz"
  name "Enclo"
  desc "MicroVM sandboxes for AI agent harnesses such as Claude Code and Codex"
  homepage "https://enclo.nstlopez.com"

  depends_on arch: :arm64
  depends_on :macos

  binary "enclo-#{version}-darwin-arm64/bin/enclo"

  postflight_steps do
    # The release is signed ad hoc and not notarized, so macOS would refuse
    # to run it while it carries the quarantine mark Homebrew gives a cask.
    run "/usr/bin/xattr",
        args: ["-dr", "com.apple.quarantine", "{{staged_path}}/enclo-{{version}}-darwin-arm64"]
  end

  zap trash: "~/.enclo"

  caveats <<~EOS
    Connect Claude Code and Codex, then start a new session of your harness:
      enclo setup

    Before `brew uninstall enclo`, remove what enclo added to your
    harnesses and your sandboxes:
      enclo uninstall
  EOS
end
