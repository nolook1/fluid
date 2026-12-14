# Booting fluid on real hardware

First target: a 2017 MacBook Pro (Intel, no T2 chip). These steps boot fluid
from a USB stick. They do not touch the internal disk, macOS, Arch Linux or
the Mac's startup-disk setting.

**Status.** fluid does not yet show anything after the loader on real
hardware: its log goes to a serial port, which a laptop does not have. The
framebuffer console and hardware report are the next Phase 6 step. Until
then, a boot shows the loader's lines and then a frozen screen; hold the
power button to switch off.

## What fluid does and does not touch

- It has no driver for the Mac's NVMe SSD yet, so it cannot read or write
  the internal disk. When the NVMe driver arrives it will be read-only.
- It does not write UEFI variables (NVRAM): the boot is chosen once from
  the boot picker, so the Mac's default startup disk stays as it is.

## 1. Find out what the Mac has (in Arch, read-only)

```sh
cat /sys/class/dmi/id/product_name          # e.g. MacBookPro14,1
ls /sys/firmware/acpi/tables/ | grep -i dmar # DMAR present = VT-d (IOMMU) available
sudo dmesg | grep -iE 'dmar|iommu' | head -20
lspci -nn
```

## 2. Build the image (on the Mac or in Arch)

```sh
git pull
cargo xtask build --release
```

The boot files are in `target/esp/release/`: `EFI/BOOT/BOOTX64.EFI` (our
loader) and `fluid/substrate.elf` (the substrate, with init and every cell
inside).

## 3. Prepare a USB stick (this erases the stick)

On macOS, find the stick's disk number first and check it twice: the
internal disk is `disk0` and is marked *internal*.

```sh
diskutil list external
diskutil eraseDisk FAT32 FLUID GPT /dev/diskN   # N = the stick, NOT disk0
cp -R target/esp/release/EFI target/esp/release/fluid /Volumes/FLUID/
diskutil eject /dev/diskN
```

In Arch, use `lsblk` to find the stick (for example `/dev/sdb`), make one
FAT32 partition on it, and copy the same two folders onto it.

A USB-C stick, or an adapter, works best. Plug it in before switching on:
the USB-C ports' controllers are powered down when nothing is plugged in.

## 4. Boot it

1. Shut the Mac down.
2. Switch it on while holding the Option (⌥) key.
3. Pick the orange **EFI Boot** entry.

To go back, hold the power button to switch off, remove the stick, and
switch on: the Mac starts as before.
