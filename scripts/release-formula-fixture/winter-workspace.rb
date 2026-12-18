# The formula scripts/release-formula.sh installs before it upgrades to the release under check. Its archive holds one
# stand-in executable that answers only --version. To rebuild it, from a directory holding that executable:
#   tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - winter-workspace | xz -9 -T1 > winter-workspace-0.0.1.tar.xz
# and put the new digest below.
class WinterWorkspace < Formula
  desc "Stand-in winter-workspace 0.0.1 to upgrade from"
  homepage "https://github.com/c5xlabs/winter-workspace"
  version "0.0.1"
  url "https://fixture.invalid/winter-workspace-0.0.1.tar.xz"
  sha256 "e9d3e4a63aa621329e02fc1e6f3a1b607f313aa73f61be2fffc09d442e4aaaee"
  license "FSL-1.1-ALv2"

  def install
    bin.install "winter-workspace"
  end
end
