# The systemd sandbox every garret unit runs in. Each unit
# adds only what is its own: user, writable paths, runtime directory.
{
  CapabilityBoundingSet = "";
  NoNewPrivileges = true;
  ProtectSystem = "strict";
  ProtectHome = true;
  PrivateTmp = true;
  PrivateDevices = true;
  ProtectKernelTunables = true;
  ProtectKernelModules = true;
  ProtectKernelLogs = true;
  ProtectControlGroups = true;
  ProtectClock = true;
  ProtectHostname = true;
  LockPersonality = true;
  RestrictNamespaces = true;
  RestrictRealtime = true;
  RestrictSUIDSGID = true;
  # Nothing here generates code at runtime.
  MemoryDenyWriteExecute = true;
  SystemCallArchitectures = "native";
  SystemCallFilter = [ "@system-service" "~@privileged" ];
  # A filtered call fails rather than killing the process: an error is logged
  # where a SIGSYS would only leave a core.
  SystemCallErrorNumber = "EPERM";
  # TCP for the listeners, S3 and OIDC; unix for the admin and nscd sockets.
  RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" ];
  UMask = "0077";
}
