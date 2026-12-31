# Bicep scanner frontend for apg. Builds the bicepfrontend binary and drops it
# into the shared frontends dir the `scanner` formula's bin/apg wrapper points
# at. Requires a current stable Rust toolchain and crates.io (serde, serde_json)
# at build time, with no C compiler. Scanning itself has NO scan-time
# dependency: the frontend is self-contained and never shells out.

class ApgBicep < Formula
  desc "Bicep scanner frontend for apg"
  homepage "https://github.com/antz29/apg"
  url "https://github.com/antz29/apg.git",
      tag:      "v0.40.0",
      revision: "c5f764b7770e50fe5c49d01fc865da03b30a8668"
  license "MIT"
  head "https://github.com/antz29/apg.git", branch: "main"

  bottle do
    root_url "https://github.com/antz29/apg/releases/download/v0.40.0"
    rebuild 25
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "fbcc093916df1fc8465c06c0908a94296ceafb6fcec7d2602dbef15738091150"
  end

  # A bottle sha256 is merged here by the bottle workflow once this formula is
  # registered there and a tagged release publishes a bottle.

  depends_on "rust" => :build
  depends_on "scanner"

  def install
    cd "src/biceplib" do
      system "cargo", "build", "--release", "--bin", "bicepfrontend"
    end
    (share/"apg/frontends").install "src/biceplib/target/release/bicepfrontend"
  end

  test do
    assert_path_exists share/"apg/frontends/bicepfrontend"
  end
end
