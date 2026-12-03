# What the garret modules share: config generation, the
# server daemons' systemd settings, and the service users.
{ lib, pkgs }:

let
  toml = pkgs.formats.toml { };

  # `pkgs.formats.toml` cannot represent null ("unsupported unit type"), and
  # every unset nullable option reaches the settings as null. Dropping the key
  # lets serde apply the Rust default, which is the only place defaults live.
  stripNulls = value:
    if lib.isAttrs value
    then lib.mapAttrs (_: stripNulls) (lib.filterAttrs (_: v: v != null) value)
    else if lib.isList value
    then map stripNulls value
    else value;
in
{
  extraSettings = lib.mkOption {
    type = toml.type;
    default = { };
    description = ''
      Raw TOML settings merged over the generated config (recursively), for
      keys that have no typed option here.
    '';
  };

  # The generated config holds no secrets: those come from files or an
  # EnvironmentFile (agenix/sops-friendly).
  configFile = name: settings: extraSettings:
    toml.generate name (lib.recursiveUpdate (stripNulls settings) extraSettings);

  # The `telemetry` options both servers take; `service` names the default
  # `service.name`.
  telemetryOptions = service: {
    enable = lib.mkEnableOption "OpenTelemetry span export to an OTLP/HTTP collector";

    endpoint = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = ''
        OTLP/HTTP base URL; spans are posted to `<endpoint>/v1/traces`.
        Null: `http://127.0.0.1:4318`, the collector's default receiver.
      '';
    };

    serviceName = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "`service.name` on exported spans. Null: `garret-${service}`, the service's own name with a `garret-` prefix.";
    };

    sampleRatio = lib.mkOption {
      type = lib.types.nullOr (lib.types.numbers.between 0.0 1.0);
      default = null;
      description = ''
        Fraction of new traces sampled, 0.0..=1.0. Children keep their
        parent's sampling decision, so a trace is sampled or not as a
        whole and a caller's decision is never overridden. Null: 1.0.
      '';
    };
  };

  # The `[telemetry]` section, present only when export is enabled: its
  # presence is what turns export on.
  telemetrySettings = telemetry: lib.optionalAttrs telemetry.enable {
    telemetry = {
      inherit (telemetry) endpoint;
      service_name = telemetry.serviceName;
      sample_ratio = telemetry.sampleRatio;
    };
  };

  # The sandbox plus what only the server daemons add.
  daemonServiceConfig = import ./sandbox.nix // {
    Restart = "on-failure";
    ProtectProc = "invisible";
    ProcSubset = "pid";
    PrivateIPC = true;
    RemoveIPC = true;
    # The binary signals READY=1 once every listener is bound.
    Type = "notify";
  };

  # A server daemon's system user, in group `garret`.
  serviceUser = name: {
    users.users.${name} = {
      isSystemUser = true;
      group = "garret";
    };
    users.groups.garret = { };
  };
}
