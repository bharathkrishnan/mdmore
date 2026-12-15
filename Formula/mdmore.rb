class Mdmore < Formula
  desc "Markdown pager with progressive rendering"
  homepage "https://github.com/bharathkrishnan/mdmore"
  license "MIT"

  on_macos do
    depends_on macos: :ventura

    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.8/mdmore-v0.1.8-aarch64-apple-darwin.tar.gz"
      sha256 "3bf8d8bb7194e23fc4f8ed3bd6031f9e025fce80d42e4f1f68dadf57c296dce7"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.8/mdmore-v0.1.8-x86_64-apple-darwin.tar.gz"
      sha256 "18404b2e58ffe351f930dfa1474d13b10c7cd7fe7f77a846084f9feb76a1bb36"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.8/mdmore-v0.1.8-aarch64-unknown-linux-musl.tar.gz"
      sha256 "9f2b59cd5d03de2b31db8f34b7a47010baccaf2f050d849966c57f99cce8664b"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.8/mdmore-v0.1.8-x86_64-unknown-linux-musl.tar.gz"
      sha256 "c6f4ea99a248b0d48c55b6e081bf00ab50a8e19af8706574dd9bf0546c6decc0"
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
