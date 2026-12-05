class Mdmore < Formula
  desc "Markdown pager with progressive rendering"
  homepage "https://github.com/bharathkrishnan/mdmore"
  license "MIT"

  on_macos do
    depends_on macos: :ventura

    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.7/mdmore-v0.1.7-aarch64-apple-darwin.tar.gz"
      sha256 "7848afca0c55edce71044df9e92e87279823f196140afaababc89626fdf7c2a9"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.7/mdmore-v0.1.7-x86_64-apple-darwin.tar.gz"
      sha256 "2127f95425fbbecab5bff5784281d3f35485b0663aebc0810221debca2745239"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.7/mdmore-v0.1.7-aarch64-unknown-linux-musl.tar.gz"
      sha256 "8afaca459498e81651afa3d296bfd6a94ea6520e3896633ea414e1be5b103983"
    end
    on_intel do
      url "https://github.com/bharathkrishnan/mdmore/releases/download/v0.1.7/mdmore-v0.1.7-x86_64-unknown-linux-musl.tar.gz"
      sha256 "8c4d7852262bf78eae245b571369f8971b4df8e96cf39ad5dff56ab7bded18e0"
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
