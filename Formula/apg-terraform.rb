# Terraform scanner frontend for apg. Builds the terraformfrontend binary and
# drops it into the shared frontends dir the `scanner` formula's bin/apg wrapper
# points at. Requires a current stable Rust toolchain and crates.io (hcl-edit
# =0.10.0, serde, serde_json) at build time, with no C compiler. Scanning itself
# has NO scan-time dependency: the frontend is self-contained and never shells out.

class ApgTerraform < Formula
  desc "Terraform scanner frontend for apg"
  homepage "https://github.com/antz29/apg"
  url "https://github.com/antz29/apg.git",
      tag:      "v0.39.0",
      revision: "133e2f70195bbb24e32c8519d2e84eb94bc037cf"
  license "MIT"
  head "https://github.com/antz29/apg.git", branch: "main"

  bottle do
    root_url "https://github.com/antz29/apg/releases/download/v0.39.0"
    rebuild 23
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "6d79ac520e394ba3a549d83fbaaf678f2ab185d1061598bc86586c6a8b1bae83"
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
