{ nixos-hardware, ... }:
_: {
  networking.hostName = "dahlia";

  hjem.users.sebastian.sebastianrasor.auto-rotate.enable = true;

  sebastianrasor = {
    laptop.enable = true;

    disko = {
      enable = true;
      device = "/dev/disk/by-id/nvme-WD_BLACK_SN770M_2TB_252272800093";
      espSize = "4G";
      swapSize = "64G";
    };

    deploy.iroh.endpointId = "85a40e250d2fc4a9661b7a20d798f3d80c914fcd3966ec3d7edf1531ad67336e";
    secrets.tpmAgeKey = "AGE-PLUGIN-TPM-1QGQQQKQQYVQQKQQZQPEQQQQQZQQPJQQTQQPSQYQQYZE5CF60SJLT8TTSPAFNFQW6XVCDSQ8XZ2TCNTSVNMMY88JY47G25QPQ5RQS2EFDXQN4F9WJC74CF5089HRMKDTW8PP6KVL7P8W8JFJNN95QQLSQYPE3NCADUYNJGJYKHLHJTKV0CJNSSTX9CXUFV8N55WJ2V8U6W8GAWQQSTLM33E8H4DNUUJUUHCN983LUJGQQ7DUTAFF02XZU46N9T73GQW2APE80YUR6P30GCXM7GADA3GHVFM9FT6SDAHJZ3GLHMXVDW3CFK0ZLP24C4TWS0FUXMQVLZ5QTF46LTTP6LS9N964XJ2VCQQ3QQZ7KQXUG0E283SD5SXJTHJ5KXW8GHQ20VCA909X2NM04ZQ99ZUTFJ57SQ7U5";
    sshd.publicKey = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAII85WkAO+BoPgHC8Vj7Y3ab3aOOLDx9e8jul4rBLAXiM";
  };

  imports = [
    nixos-hardware.nixosModules.framework-12-intel-core-series3
    ./hardware-configuration.nix
  ];

  system.stateVersion = "25.11";
}
