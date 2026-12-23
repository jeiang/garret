# SQLite as a static library for the Blood port, without the parts Garret never
# calls. Each connection stays on one thread at a time, hence THREADSAFE=2.
{ stdenv, fetchurl, unzip }:
stdenv.mkDerivation {
  pname = "sqlite-static";
  version = "3.53.3";
  src = fetchurl {
    url = "https://sqlite.org/2026/sqlite-amalgamation-3530300.zip";
    hash = "sha256-ZGQh4SqsEQKC74zGjxpi1LsV/HuPCdoLU+Ke5pBQBDE=";
  };
  nativeBuildInputs = [ unzip ];
  dontConfigure = true;
  buildPhase = ''
    $CC -O2 -ffunction-sections -fdata-sections -c sqlite3.c \
      -DSQLITE_THREADSAFE=2 \
      -DSQLITE_DEFAULT_MEMSTATUS=0 \
      -DSQLITE_DQS=0 \
      -DSQLITE_LIKE_DOESNT_MATCH_BLOBS \
      -DSQLITE_MAX_EXPR_DEPTH=0 \
      -DSQLITE_OMIT_DEPRECATED \
      -DSQLITE_OMIT_LOAD_EXTENSION \
      -DSQLITE_OMIT_SHARED_CACHE \
      -DSQLITE_USE_ALLOCA
    $AR rcs libsqlite3-static.a sqlite3.o
  '';
  installPhase = ''
    # Not libsqlite3.a: a shared libsqlite3 on the link path would win.
    install -Dm644 libsqlite3-static.a $out/lib/libsqlite3-static.a
  '';
}
