# Boots the NixOS module and probes the service.
self:
{ pkgs, ... }:
{
  name = "slopfarm";
  nodes.machine = {
    imports = [ self.nixosModules.default ];
    services.slopfarm = {
      enable = true;
      credentials.alice = "${pkgs.writeText "alice-key" "alice-secret"}";
      settings = {
        database.keep_days = 7;
        providers.nowhere.base_url = "http://127.0.0.1:9/v1";
        providers.elsewhere.base_url = "http://127.0.0.1:10/v1";
        aliases.fast = [
          "nowhere/small"
          "elsewhere/small"
        ];
        clients.alice = {
          key_file = "/run/credentials/slopfarm.service/alice";
          models = [ "fast" ];
        };
        # No key file: slopfarm creates one in its state directory. No models: only the
        # routing models, which need Artificial Analysis.
        clients.bob = { };
      };
    };
  };

  testScript = ''
    machine.wait_for_unit("slopfarm.service")
    machine.wait_for_open_port(8484)

    bob = machine.succeed("cat /var/lib/slopfarm/keys/bob").strip()
    assert bob.startswith("sf-"), bob
    assert machine.succeed("stat -c %a /var/lib/slopfarm/keys/bob").strip() == "600"

    request = "curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8484/v1/chat/completions -d '{\"model\": \"fast\", \"messages\": []}'"
    assert machine.succeed(request) == "401"
    # Both providers of the alias are down.
    assert machine.succeed(request + " -H 'Authorization: Bearer alice-secret'") == "502"
    assert machine.succeed(request.replace("fast", "nowhere/x") + f" -H 'Authorization: Bearer {bob}'") == "403"
    assert "fast" in machine.succeed("curl -sf http://127.0.0.1:8484/v1/models -H 'Authorization: Bearer alice-secret'")
    # The farm is open; the dashboard asks for the password that slopfarm created.
    assert "organically harvested" in machine.succeed("curl -sf http://127.0.0.1:8484/")
    password = machine.succeed("cat /var/lib/slopfarm/password").strip()
    assert machine.succeed("stat -c %a /var/lib/slopfarm/password").strip() == "600"
    stats = "curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8484/stats"
    assert machine.succeed(stats) == "401"
    assert machine.succeed(stats + f" -u farmer:{password}") == "200"

    machine.wait_until_succeeds("journalctl -u slopfarm.service -o cat | grep -q 'chat/completions 502'")
    machine.succeed("test -s /var/lib/slopfarm/slopfarm.db")
    machine.succeed("systemctl stop slopfarm.service")
    machine.succeed("journalctl -u slopfarm.service -o cat | grep -q stopped")
  '';
}
