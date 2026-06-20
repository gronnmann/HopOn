# HopOn

ESP32 Rust departure board for nearby EnTur bus stops.

The app connects to Wi-Fi, calls Entur Journey Planner v3 over HTTPS every 15 seconds, parses the departure JSON, and renders three stop columns on an ST7796 display.

## Hardware

- ESP32 WROOM-style board
- ST7796 SPI display
- Display wiring used by `src/bin/main.rs`:
  - SCK: GPIO14
  - MOSI: GPIO13
  - MISO: GPIO12
  - CS: GPIO15
  - DC: GPIO2
  - Backlight: GPIO27

## Wi-Fi Secrets

Do not put real Wi-Fi credentials in Rust source.

Copy the example file and edit it locally:

```sh
cp secrets.example.env secrets.env
```

`secrets.env` should contain:

```sh
HOPON_WIFI_SSID=your-wifi-name
HOPON_WIFI_PASSWORD=your-wifi-password
```

`secrets.env` is ignored by git. `build.rs` reads it and exports the values at compile time. You can also set `HOPON_WIFI_SSID` and `HOPON_WIFI_PASSWORD` as shell environment variables instead; environment variables take priority over `secrets.env`.

## Stop Configuration

Tracked stops and filtering live in a local `tracked_stops.json` file. This file is ignored by git so each device/user can have their own stops and filter choices.

Create it from the example:

```sh
cp tracked_stops.example.json tracked_stops.json
```

Minimal config:

```json
{
  "trackedStops": [
    {
      "header": "Name 1",
      "stopId": "NSR:StopPlace:{id 1}"
    },
    {
      "header": "Name 2",
      "stopId": "NSR:StopPlace:{id 2}"
    },
    {
      "header": "Name 3",
      "stopId": "NSR:StopPlace:{id 3}"
    }
  ],
  "filter": {
    "mode": "all",
    "rules": []
  }
}

```

The current display layout expects exactly three tracked stops.

Filter modes:

- `all`: show all bus departures.
- `whitelist`: show only matching rules.
- `blacklist`: hide matching rules.

Rule format:

```json
{
  "line": "1",
  "directions": ["Sentrum"]
}
```

If `directions` is missing or empty, the rule matches every direction for that line. If `directions` contains values, the destination text must contain one of them.

Whitelist example:

```json
{
  "filter": {
    "mode": "whitelist",
    "rules": [
      { "line": "1", "directions": ["Sentrum"] },
      { "line": "20" }
    ]
  }
}
```

Blacklist example:

```json
{
  "filter": {
    "mode": "blacklist",
    "rules": [
      { "line": "70" },
      { "line": "1", "directions": ["Sentrum"] }
    ]
  }
}
```

## Commands

Check that the project compiles:

```sh
cargo check
```

Build the firmware:

```sh
cargo build
```

Flash and monitor:

```sh
cargo run
```

The runner is configured in `.cargo/config.toml` and uses `espflash`.

## Entur

The app queries:

```text
https://api.entur.io/journey-planner/v3/graphql
```
The display shows a colored route badge, minutes until departure, the scheduled/expected `HH:MM`, and destination text. The visible list is capped to keep text readable.

## Notes

- TLS currently uses `TlsVerify::None` because the no-std embedded TLS path used here does not perform normal web PKI certificate verification. This is acceptable for a learning project with public departure data, but not production-grade HTTPS validation.
- The screen redraw is region-based: static headers/grid are drawn once, changed departure rows are redrawn on update, and failed updates only touch the status line.
