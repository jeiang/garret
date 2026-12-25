# NixOS VM test for the service modules: the Pusher and the Puller as separate
# users sharing the database, over a local versitygw. A path goes all the way
# round, under both units' systemd sandboxes: the client pushes it, the Pusher
# stores it, the Puller serves it back.
self:
{ pkgs, ... }:

let
  packages = self.packages.${pkgs.stdenv.hostPlatform.system};

  # Throwaway, trusted nowhere.
  signingKey = pkgs.runCommand "garret-test-signing-key" { } ''
    ${packages.garret-admin}/bin/garret-admin key generate garret-test-1 $out
  '';

  # The stand-in OIDC issuer: a JWKS for the Pusher, and one long-lived token.
  issuerUrl = "http://127.0.0.1:8090";
  oidc = pkgs.runCommand "garret-test-oidc"
    { nativeBuildInputs = [ (pkgs.python3.withPackages (ps: [ ps.pyjwt ps.cryptography ])) ]; }
    ''
      mkdir $out
      python3 - <<'EOF'
      import json, os, jwt
      from cryptography.hazmat.primitives.asymmetric import rsa
      out = os.environ["out"]
      key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
      jwk = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(key.public_key()))
      jwk.update({"kid": "test-1", "use": "sig", "alg": "RS256"})
      json.dump({"keys": [jwk]}, open(f"{out}/jwks.json", "w"))
      claims = {"iss": "${issuerUrl}", "aud": "garret", "sub": "client", "exp": 4102444800}
      open(f"{out}/token", "w").write(jwt.encode(claims, key, algorithm="RS256", headers={"kid": "test-1"}))
      EOF
    '';

  # A fixed key, set in the gateway's environment rather than created, so the
  # credentials file can be static.
  s3KeyId = "GK0123456789abcdef01234567";
  s3Secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
  s3 = {
    bucket = "garret";
    endpointUrl = "http://127.0.0.1:3900";
    region = "us-east-1";
    credentialsFile = "/etc/garret/s3.env";
  };

  db = "/var/lib/garret/garret.db";
  # A write lock: the Puller's last-accessed bumps take one.
  writeLock = "${pkgs.sqlite}/bin/sqlite3 ${db} 'BEGIN IMMEDIATE; COMMIT;'";
in
{
  name = "garret-module";

  nodes.cache = {
    imports = [ self.nixosModules.pusher self.nixosModules.puller ];

    virtualisation.memorySize = 2048;
    environment.systemPackages = [ packages.garret packages.garret-admin pkgs.curl ];
    environment.etc = {
      "garret/signing-key" = {
        source = signingKey;
        mode = "0400";
        user = "garret";
        group = "garret";
      };
      "garret/s3.env".text = ''
        AWS_ACCESS_KEY_ID=${s3KeyId}
        AWS_SECRET_ACCESS_KEY=${s3Secret}
      '';
      "garret/client.toml".text = ''
        endpoint = "http://127.0.0.1:8080"
        [oidc]
        audience = "garret"
      '';
    };

    systemd.services.versitygw = {
      wantedBy = [ "multi-user.target" ];
      environment = {
        ROOT_ACCESS_KEY = s3KeyId;
        ROOT_SECRET_KEY = s3Secret;
      };
      serviceConfig = {
        ExecStart = "${pkgs.versitygw}/bin/versitygw --port 127.0.0.1:3900 posix /var/lib/versitygw";
        StateDirectory = "versitygw";
      };
    };

    services.garret = {
      pusher = {
        enable = true;
        inherit s3;
        signingKeyFiles = [ "/etc/garret/signing-key" ];
        oidc = [{ issuer = issuerUrl; audience = "garret"; jwks_url = "${oidc}/jwks.json"; }];
        # fsck needs the [gc] section; far above test usage, so GC never evicts.
        quotaBytes = 10737418240;
        fsck = { calendar = "weekly"; extraArgs = [ "--verify-sizes" ]; };
      };
      puller = {
        enable = true;
        s3.credentialsFile = s3.credentialsFile;
      };
    };
  };

  testScript = ''
    def as_puller(cmd):
        return f"runuser -u garret-puller -- {cmd}"

    cache.wait_for_unit("versitygw.service")
    cache.wait_until_succeeds(
        "curl -sf -o /dev/null --aws-sigv4 aws:amz:us-east-1:s3"
        " --user ${s3KeyId}:${s3Secret} -X PUT http://127.0.0.1:3900/garret"
    )

    cache.wait_for_unit("garret-pusher.service")
    # /ready answers once the Puller has opened the database, which it can
    # only do through the group.
    cache.wait_until_succeeds("curl -fsS http://127.0.0.1:8081/ready")

    with subtest("the Puller runs as its own user and can write the database"):
        cache.succeed('test "$(systemctl show -P User garret-puller)" = garret-puller')
        cache.succeed(as_puller("${writeLock}"))
        cache.fail(as_puller("touch /var/lib/garret/planted"))

    with subtest("the Puller reaches neither the signing key nor the admin socket"):
        cache.wait_for_file("/run/garret/admin.sock")
        cache.fail(as_puller("cat /etc/garret/signing-key"))
        cache.fail(as_puller("garret-admin status"))
        cache.succeed("garret-admin status")

    with subtest("a pushed path is stored and served back"):
        path = cache.succeed(
            "head -c 65536 /dev/urandom > /tmp/blob && nix-store --add /tmp/blob"
        ).strip()
        nix_command = "NIX_CONFIG='extra-experimental-features = nix-command'"
        cache.succeed(
            f"{nix_command} GARRET_TOKEN=$(cat ${oidc}/token)"
            f" garret --config /etc/garret/client.toml push {path}"
        )
        key = cache.succeed("garret-admin key show /etc/garret/signing-key").strip()
        cache.succeed(
            f"{nix_command} nix store verify"
            f" --store http://127.0.0.1:8081 --option trusted-public-keys '{key}' {path}"
        )

    with subtest("an online backup lands beside the database, owner-only"):
        cache.succeed("garret-admin backup /var/lib/garret/backup.db")
        cache.succeed('test "$(stat -c %U:%a /var/lib/garret/backup.db)" = garret:600')

    with subtest("the scheduled fsck finds a consistent cache"):
        cache.succeed("systemctl is-enabled garret-fsck.timer")
        cache.succeed("systemctl start garret-fsck.service")

    with subtest("the Puller starts while the Pusher cannot"):
        cache.succeed("systemctl stop garret-puller garret-pusher")
        # The Pusher opens the database, then fails on a key it cannot read;
        # its clean close must leave the -wal and -shm the Puller cannot make.
        cache.succeed("chown root /etc/garret/signing-key")
        cache.execute("systemctl start --no-block garret-pusher")
        cache.wait_until_succeeds("systemctl is-failed garret-pusher")
        cache.succeed("systemctl start garret-puller")
        cache.wait_until_succeeds("curl -fsS http://127.0.0.1:8081/ready", timeout=60)
        cache.succeed("chown garret /etc/garret/signing-key")
        cache.succeed("systemctl reset-failed garret-pusher")
        cache.succeed("systemctl start garret-pusher")

    with subtest("files left by a module without the split are repaired on start"):
        cache.succeed("systemctl stop garret-puller garret-pusher")
        cache.succeed("chmod 0755 /var/lib/garret && chmod 0644 ${db}*")
        cache.succeed("systemctl start garret-pusher garret-puller")
        cache.wait_until_succeeds("curl -fsS http://127.0.0.1:8081/ready")
        cache.succeed(as_puller("${writeLock}"))
        cache.succeed('test "$(stat -c %a /var/lib/garret)" = 750')
  '';
}
