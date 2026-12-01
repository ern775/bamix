# Binary cache machine: harmonia serves the store, and a restricted user accepts pushes.
# Setup steps are in docs/cache-setup.md.
#
# Two keys are involved:
#   cache key  - secret stays on this machine. harmonia signs what it serves with it;
#                clients put its public half in `trusted-public-keys`.
#   worker key - secret stays on the build machine. Workers sign what they build, and this
#                machine trusts the public half, so pushing needs no trusted-user.
{ config, pkgs, lib, ... }:
let
  # Contents of worker.pub (nix-store --generate-binary-cache-key bamix-worker-1 ...)
  workerPublicKey = "bamix-worker-1:REPLACE_WITH_CONTENTS_OF_worker.pub";
  # Contents of ~/.ssh/bamix-push.pub from the build machine
  pushSshKey = "ssh-ed25519 REPLACE_WITH_bamix-push.pub bamix-worker";
in
{
  # harmonia runs as a systemd DynamicUser and loads the key with LoadCredential, so the key
  # file stays owned by root with mode 0600 and must not be chowned. The service is socket
  # activated: harmonia.socket listens on port 5000 and the service starts on the first request.
  services.harmonia.cache.enable = true;
  services.harmonia.cache.signKeyPaths = [ "/var/lib/harmonia/cache-priv-key.pem" ];

  # Plain HTTP, open only on the Tailscale interface. Serving it elsewhere would need TLS
  # in front; without Tailscale use `networking.firewall.allowedTCPPorts` instead.
  networking.firewall.interfaces."tailscale0".allowedTCPPorts = [ 5000 ];

  nix.settings.trusted-public-keys = [ workerPublicKey ];

  services.openssh.enable = lib.mkDefault true; # keeps whatever port is already configured

  users.groups.bamix-push = { };
  users.users.bamix-push = {
    isSystemUser = true;
    group = "bamix-push";
    home = "/var/empty";
    shell = pkgs.bash; # sshd runs the forced command through the login shell
    openssh.authorizedKeys.keys = [
      # `restrict` turns off forwarding and ptys. The forced command limits the key to the
      # Nix daemon protocol.
      ''restrict,command="${config.nix.package}/bin/nix-daemon --stdio" ${pushSshKey}''
    ];
  };
}
