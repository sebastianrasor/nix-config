{ nixos-hardware, ... }:
{ lib, ... }:
{
  networking.hostName = "azalea";

  # Match dahlia/sakura's restricted /boot permissions without editing hardware-configuration.nix.
  fileSystems."/boot".options = lib.mkForce [
    "fmask=0077"
    "dmask=0077"
  ];

  # TODO: Re-enable suspend-then-hibernate once boot.resumeDevice and resume_offset are set:
  #   sudo filefrag -v /nix/persist/swapfile | awk '$1=="0:" {print substr($4, 1, length($4)-2)}'
  #   boot.resumeDevice = "/dev/disk/by-uuid/3e50da91-9d68-4888-819f-0a9de1903be7";
  #   boot.kernelParams = [ "resume_offset=<offset>" ];
  services.logind.settings.Login = {
    HandleLidSwitch = lib.mkForce "suspend";
    HandlePowerKey = lib.mkForce "suspend";
  };

  sebastianrasor = {
    laptop.enable = true;

    deploy.iroh.endpointId = "b5323a88b70423e95d994d5e219bec2ad83aa9c513ef091ed2d9b02af6470bcd";
    # https://forum.makemkv.com/forum/viewtopic.php?p=203406
    # makemkv.enable = true;
    secrets.tpmAgeKey = "AGE-PLUGIN-TPM-1QGQQQKQQYVQQKQQZQPEQQQQQZQQPJQQTQQPSQYQQYRVHE8LC9GY4TT2SN3X9L22W0H7F0EPEQCZNR6JLZNUVJD9D769RXQPQ022JU0EE3WP5UWKK3F2P6CX0DE0M0SE5RTNDPW7CRJ52XR5JQDYSQLSQYQ6WCCYP4WUVVXM6RRKPF4ZCDJYQFP9NYG7C2PJXM4KU950QPF5VVQQS63HT5AKHD5KSRXEG2N3D3YZYFGJMJTGWSG3RNHQ7KFNHT9EPXZHQTC8MV3HP7K2Q7Y4KM70F6FU8QE2PP86KSPVXKP9WZHNHRXETMFWNLR7JRT4ATKY6L63UFZ5X7E3XUNKV70DUSE290K95QQ3QQZ7RLP4L9T0PXEWE3TFP8MLZF4U4CSDR9FN6HD74QWQSY08JXN80JYAVVW74";
    sshd.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIO5pVGXbupdNG/9acDwOd6loG8CBBaNsreyoYCY4at9J";
    steam.enable = true;
    unas = {
      enable = true;
      lazyMedia.enable = true;
    };
  };

  hardware.framework.laptop13.audioEnhancement.enable = true;

  imports = [
    nixos-hardware.nixosModules.framework-13-7040-amd
    ./hardware-configuration.nix
  ];

  system.stateVersion = "23.11";
}
