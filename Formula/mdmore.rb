class Mdmore < Formula
  desc "Markdown pager with progressive rendering"
  homepage "https://github.com/bharathkrishnan/mdmore"
  license "MIT"

  on_macos do
    depends_on macos: :ventura

    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.6/mdmore-v0.1.6-aarch64-apple-darwin.tar.gz"
      sha256 "cf884fcd77070168c5d3aa90ce7922ea9a1076bd8546cf4d945b27163b84240b"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.6/mdmore-v0.1.6-x86_64-apple-darwin.tar.gz"
      sha256 "9796f195fce68e94646fd47aaf5cca099425a33e1f2169d590dba2588f1d3527"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.6/mdmore-v0.1.6-aarch64-unknown-linux-musl.tar.gz"
      sha256 "85f46a8ec3870896cd49b5f6245665b6441f9cf9514fa705d79e3e9b1cb2b357"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.6/mdmore-v0.1.6-x86_64-unknown-linux-musl.tar.gz"
      sha256 "8fc4326c93a18597250b79c7ebf4e35ad219930fe09df4077d864a8795d58030"
    end
  end

  def install
    bin.install "mdmore"
    doc.install "README.md", "docs"
  end

  test do
    assert_match "mdmore #{version}", shell_output("#{bin}/mdmore --version")
    (testpath/"sample.md").write("# Sample\n\n**hello** `world`\n")
    assert_equal "# Sample\n\nhello world\n\n", shell_output("#{bin}/mdmore --plain sample.md")
  end
end
