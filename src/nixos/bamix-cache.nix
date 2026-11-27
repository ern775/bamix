# Bamix binary cache machine (NixOS): harmonia + a locked-down push user.
#
# The harmonia part is checked against the current nixpkgs module (option names, service
# behaviour). The push path (forced-command ssh key + worker signature) is not tested yet.
# See docs/cache-setup.md.
#
# Two separate keys are involved:
#   - cache key  (secret stays on this machine): harmonia signs everything it serves with it;
#                clients/workers put its PUBLIC half in `trusted-public-keys`.
#   - worker key (secret stays on the build machine): workers sign results before pushing;
#                this machine trusts its PUBLIC half so the daemon accepts the pushed paths
#                without making the push user a `trusted-user`.
{ config, pkgs, lib, ... }:
let
  # Contents of worker.pub (nix-store --generate-binary-cache-key bamix-worker-1 ...)
  workerPublicKey = "bamix-worker-1:REPLACE_WITH_CONTENTS_OF_worker.pub";
  # Contents of ~/.ssh/bamix-push.pub from the build machine
  pushSshKey = "ssh-ed25519 REPLACE_WITH_bamix-push.pub bamix-worker";
in
{
  # --- serving -------------------------------------------------------------------------
  # Current nixpkgs names (the flat `services.harmonia.enable` / `.signKeyPaths` are renamed
  # and only work with a warning). The service runs as a systemd DynamicUser and reads the
  # key through LoadCredential, so the key file must stay root-owned (0600): do NOT chown it.
  # It is socket-activated: harmonia.socket listens on port 5000 and the service starts on
  # the first request.
  services.harmonia.cache.enable = true;
  services.harmonia.cache.signKeyPaths = [ "/var/lib/harmonia/cache-priv-key.pem" ];

  # Plain HTTP, reachable only over Tailscale (the laptop's 100.x address). TLS (reverse
  # proxy) is a Phase 11 item. Not on Tailscale? Use `networking.firewall.allowedTCPPorts`.
  networking.firewall.interfaces."tailscale0".allowedTCPPorts = [ 5000 ];

  # --- receiving pushes ----------------------------------------------------------------
  nix.settings.trusted-public-keys = [ workerPublicKey ];

  services.openssh.enable = lib.mkDefault true; # keep whatever port you already use

  users.groups.bamix-push = { };
  users.users.bamix-push = {
    isSystemUser = true;
    group = "bamix-push";
    home = "/var/empty";
    shell = pkgs.bash; # sshd runs the forced command through the login shell
    openssh.authorizedKeys.keys = [
      # `restrict` disables forwarding/pty; the forced command means this key can only
      # speak the Nix daemon protocol, nothing else.
      ''restrict,command="${config.nix.package}/bin/nix-daemon --stdio" ${pushSshKey}''
    ];
  };
}
