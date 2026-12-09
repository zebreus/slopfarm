# NixOS module: runs slopfarm as a hardened systemd service.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.slopfarm;
  toml = pkgs.formats.toml { };
  # Checked while the system is built, so that a mistake fails the build rather than
  # the service.
  configFile = pkgs.runCommand "slopfarm.toml" { } ''
    cp ${toml.generate "slopfarm.toml" cfg.settings} $out
    ${lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
      ${lib.getExe cfg.package} --check $out
    ''}
  '';
in
{
  options.services.slopfarm = {
    enable = lib.mkEnableOption "slopfarm, an OpenAI-compatible LLM gateway";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "slopfarm.packages.\${system}.default";
      description = "The slopfarm package.";
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      description = ''
        The configuration file; see `slopfarm --help`. It is checked while the system
        is built, without the files it names. Files default to the state
        directory /var/lib/slopfarm: the database, the dashboard's `password`, and the
        keys that slopfarm creates for clients without `key_file`. Name secrets by path,
        for example a file from {option}`services.slopfarm.credentials` as
        `/run/credentials/slopfarm.service/<name>`.
      '';
      example = lib.literalExpression ''
        {
          listen = "127.0.0.1:8484";
          database.keep_days = 90;
          providers.openrouter = {
            base_url = "https://openrouter.ai/api/v1";
            api_key_file = "/run/credentials/slopfarm.service/openrouter";
          };
          aliases.smart = [ "openrouter/openai/gpt-5" "openrouter/anthropic/claude-sonnet-5" ];
          # The key appears in /var/lib/slopfarm/keys/alice.
          clients.alice.models = [ "smart" ];
        }
      '';
    };

    credentials = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = ''
        Secret files that systemd passes to the service as credentials, by name. The
        service reads them as `/run/credentials/slopfarm.service/<name>`.
      '';
      example = {
        openrouter = "/run/secrets/openrouter";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.slopfarm = {
      description = "slopfarm LLM gateway";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} ${configFile}";
        Restart = "on-failure";
        DynamicUser = true;
        StateDirectory = "slopfarm";
        LoadCredential = lib.mapAttrsToList (name: path: "${name}:${path}") cfg.credentials;

        CapabilityBoundingSet = "";
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        NoNewPrivileges = true;
        PrivateDevices = true;
        PrivateTmp = true;
        ProtectClock = true;
        ProtectControlGroups = true;
        ProtectHome = true;
        ProtectHostname = true;
        ProtectKernelLogs = true;
        ProtectKernelModules = true;
        ProtectKernelTunables = true;
        ProtectProc = "invisible";
        ProtectSystem = "strict";
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
          "AF_UNIX"
        ];
        RestrictNamespaces = true;
        RestrictRealtime = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
        ];
        UMask = "0077";
      };
    };
  };
}
