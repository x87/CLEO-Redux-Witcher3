# CLEO Redux for The Witcher 3

This plugin integrates [CLEO Redux](https://re.cleo.li/) with the game Witcher 3: The Wild Hunt, allowing running script mods written in JavaScript and TypeScript:

```ts
const player = Global.GetWitcherPlayer();
const pos = player.getWorldPosition();
player.teleport({ x: pos.x, y: pos.y, z: pos.z + 2.0 });
```

## Supported Game Versions

- The Witcher 3: Wild Hunt v5.0.17.31492 / Steam

## Installation

Everything goes into `...\The Witcher 3\bin\x64_dx12\`.

1. Install [CLEO Redux 1.6 or newer](https://github.com/cleolibrary/CLEO-Redux/releases)
2. Install [Ultimate ASI Loader x64](https://github.com/ThirteenAG/Ultimate-ASI-Loader/releases) renamed to `version.dll`. Skip if already installed via the CLEO Redux installer.
3. Unzip the [plugin archive](https://github.com/x87/CLEO-Redux-Witcher3/releases)

You should have:

* `...\x64_dx12\version.dll`
* `...\x64_dx12\cleo_redux64.asi`
* `...\x64_dx12\CLEO\CLEO_PLUGINS\witcher3.cleo`
* `...\x64_dx12\CLEO\.config\manifest.json`
* `...\x64_dx12\CLEO\.config\witcher3_5.0.17.31492.gps`
* `...\x64_dx12\CLEO\.config\witcher3.json`


## Your First Script

Put a `.ts` or `.js` file into `CLEO\` folder. Scripts start automatically on a new game / save load, and reload if you change the file.

`CLEO\jump.ts`: press F8 to lift Geralt two metres:

```ts
import { KeyCode } from "./.config/enums";

let player = Global.GetWitcherPlayer();
while (true) {
  wait(0);
  if (Pad.IsKeyDown(KeyCode.F8)) {
    const pos = player.getWorldPosition();
    player.teleport({ x: pos.x, y: pos.y, z: pos.z + 2.0 });
    log("up we go");
  }
}
```

For a more elaborated example, see the [Airbreak script](https://gist.github.com/x87/b5c1eec0ba628f917cfc918eed561be2).

[![Watch on YouTube](https://github.com/user-attachments/assets/cbf83309-97cc-4137-98a1-4a4b82583ec1)](https://www.youtube.com/watch?v=qj5LqEY9mQw)

Consult `CLEO\.config\witcher3.d.ts` for available scripting API (classes, methods, enums). Check the [CLEO Redux documentation](https://re.cleo.li/docs/) for additional tips and tricks.

## Scripting Basics

|                                                  |                                                                  |
| ------------------------------------------------ | ---------------------------------------------------------------- |
| `wait(ms)`                                       | pause the script and yield control to the game (`0` for 1 frame) |
| `log(...)`                                       | write to `cleo_redux.log`                                        |
| `showTextBox(text)`                              | HUD notification                                                 |
| `Pad.IsKeyDown(code)` / `Pad.IsKeyPressed(code)` | key just went down / is held                                     |
| `Global.<Name>(...)`                             | call a global game function                                      |
| `obj.method(...)`                                | call a method on a game object                                   |

## Troubleshooting

| Symptom                  | Cause                                                          |
| ------------------------ | -------------------------------------------------------------- |
| No log                   | CLEO Redux not loaded: missing ASI loader, or wrong exe folder |
| `skipped … version … !=` | Unsupported game version                                       |

## License

MIT.

CLEO Redux itself is a separate project under its own [freeware license](https://github.com/cleolibrary/CLEO-Redux/blob/master/LICENSE.txt).

The Witcher 3 belongs to CD Projekt Red. This project is not affiliated nor endorsed by them. No game code and/or files is shipped here.
