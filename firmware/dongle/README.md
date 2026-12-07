# scurry dongle firmware (ESP32-C3)

ESP-IDF C firmware for the ESP32-C3 BLE HID dongle. It presents itself as a
Bluetooth mouse and keyboard to up to four bonded targets concurrently,
receives pointer/keyboard events and layout updates from `scurry-ctl` over USB
CDC or a custom BLE GATT service, and links the `#![no_std]` Rust layout engine
from `crates/scurry-ffi` (`riscv32imc-unknown-none-elf`).

## Hardware pinout

| Function | GPIO | Notes |
|---|---|---|
| OLED SDA | GPIO5 | Optional 0.42" SSD1306 72x40 I2C OLED at `0x3C` (400 kHz); runs headless if absent |
| OLED SCL | GPIO6 | |
| Status LED | GPIO8 | Active-low; blinks during pairing window, solid when >= 1 target is connected |
| Button | GPIO9 | Active-low (`BOOT`); 1 press toggles OLED screen, 2 presses shows BT address, 3 presses opens pairing window |

## Building

Enter the ESP-IDF development shell from the repository root:

```sh
nix develop .#esp
cd firmware/dongle
idf.py set-target esp32c3
idf.py build
```

This produces the OTA app image at `build/hidd_demos.bin`.

To produce a single merged factory image (bootloader, partition table, otadata,
and app) for provisioning a blank board:

```sh
idf.py merge-bin -o build/scurry-dongle-esp32c3-factory.bin
```

## Flashing

- **Blank board**: `scurry-ctl provision --file build/scurry-dongle-esp32c3-factory.bin`
  (or `idf.py -p <port> flash`).
- **Running dongle (OTA over USB or BLE)**: `scurry-ctl flash --file build/hidd_demos.bin`.
