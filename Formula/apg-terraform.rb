# Terraform scanner frontend for apg. Builds the terraformfrontend binary and
# drops it into the shared frontends dir the `scanner` formula's bin/apg wrapper
# points at. Requires a current stable Rust toolchain and crates.io (hcl-edit
# =0.10.0, serde, serde_json) at build time, with no C compiler. Scanning itself
# has NO scan-time dependency: the frontend is self-contained and never shells out.

class ApgTerraform < Formula
  desc "Terraform scanner frontend for apg"
  homepage "https://github.com/antz29/apg"
  url "https://github.com/antz29/apg.git",
      tag:      "v0.37.0",
      revision: "6d2dc165a13749a25707461185f9ce5f09e2347c"
  license "MIT"
  head "https://github.com/antz29/apg.git", branch: "main"

  bottle do
    root_url "https://github.com/antz29/apg/releases/download/v0.37.0"
    rebuild 10
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "122829aba0b027a696cfbe4ef94ffb90d634341ecf8286a7437f1ab5b9b2e4e5"
  end

  # A bottle sha256 is merged here by the bottle workflow once this formula is
  # registered there and a tagged release publishes a bottle.

  depends_on "rust" => :build
  depends_on "scanner"

  def install
    cd "src/terraformlib" do
      system "cargo", "build", "--release", "--bin", "terraformfrontend"
    end
    (share/"apg/frontends").install "src/terraformlib/target/release/terraformfrontend"
  end

  test do
    assert_path_exists share/"apg/frontends/terraformfrontend"
  end
end
