# szk

A Simple CLI for Szkopuł.

![demo](assets/demo.gif)

## Installation


```sh
cargo install szk
```

## Authentication

Create an API token in Szkopuł (account menu → "Twój token API") and export it as `SZK_TOKEN`.

bash / zsh:

```sh
export SZK_TOKEN="xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
```

fish:

```fish
set -Ux SZK_TOKEN "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
```

## Usage

Set the current task for this terminal session:

```sh
szk t https://szkopul.edu.pl/c/<contest>/p/<problem>/
```

The task stays set until you replace it or score 100 points in the current one.

Submit a solution:

```sh
szk s main.cpp
```

Or pass the task inline:

```sh
szk s main.cpp -t https://szkopul.edu.pl/c/<contest>/p/<problem>/
```

Open your latest submission in the browser:

```sh
szk o
```

Run `szk help` or `szk <command> --help` for usage.

## Commands

* `submit`, `s` – submit a solution and wait for the verdict
* `task`, `t` – set the current task for this terminal session
* `open`, `o` – open the latest submission in the browser
* `help`, `h` – print help

## Options

* `-t`, `--task <URL>` – task URL for `submit` or `open`
* `--interval <TIME>` – polling interval (default: `100ms`)
* `--timeout <TIME>` – maximum wait (default: `5m`)

## License

MIT
