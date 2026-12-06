#!/usr/bin/env python3
# fmt: off
#MISE description="Generate GIFs from VHS tapes"
#MISE tools={python = "3.12", vhs = "2.0"}
# fmt: on

"""
Generate GIFs from VHS tapes
"""

import argparse
import glob
import os
import re
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread

TAPE_DIR = "tapes/"
OUTPUT_REGEX = re.compile(r"^Output \"(?P<path>.*)\"$")
GIF_MD_FILE = "gifs.md"
SKIP_ENV_VAR = "SLUMBER_SKIP_GIF_CHECK"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check", action="store_true", help="Check if all GIFs are up to date"
    )
    parser.add_argument("tapes", nargs="*", help="Generate or check specific tapes")
    args = parser.parse_args()

    tapes = [get_tape_path(tape) for tape in args.tapes]
    if args.check:
        check_all(tapes)
    else:
        generate_all(tapes)


def generate_all(tapes: list[str]) -> None:
    if not tapes:
        tapes = get_tapes()
    print(f"Generating GIFs for: {tapes}")

    run(["cargo", "build"])

    threads: list[Thread] = []
    gifs: list[str] = []
    for tape in tapes:

        def do_it() -> None:
            gif = generate(tape)
            gifs.append(gif)

        thread = Thread(target=do_it)
        thread.start()
        threads.append(thread)

    for thread in threads:
        thread.join()

    # Add the GIFs to a markdown file so we can check them in one spot
    with open(GIF_MD_FILE, "w") as f:
        f.writelines(f"{gif}\n\n![]({gif})\n" for gif in sorted(gifs))

    print(f"Don't forget to check all GIFs in {GIF_MD_FILE} before pushing!")


def generate(tape_path: str) -> str:
    """Generate a single GIF. Return the path to the generated GIF"""
    with TemporaryDirectory() as temp_dir:
        run(
            ["vhs", tape_path],
            # Use a temporary dir for the DB/config so each gif is isolated
            env={
                "SLUMBER_DATA_DIRECTORY": temp_dir,
                "SLUMBER_CONFIG_PATH": os.path.join(temp_dir, "config.yml"),
                # Disable mise's env vars, otherwise they get pulled back in by
                # the cargo shim
                "MISE_NO_ENV": "1",
            },
        )
    return get_gif_path(tape_path)


def check_all(tapes: list[str]) -> None:
    """Check all GIFs to see if any are outdated"""
    # Allow skipping the check for releases that really definitely don't
    # change TUI behavior. Env var allows it to be set without code changes
    if os.environ.get(SKIP_ENV_VAR, "").lower() == "true":
        print(f"WARNING: {SKIP_ENV_VAR} is set, skipping gif check")
        return

    if not tapes:
        tapes = get_tapes()
    latest_commit = run(["git", "rev-parse", "HEAD"])
    failed: list[str] = []
    for tape in tapes:
        gif = get_gif_path(tape)
        good = check(gif_path=gif, latest_commit=latest_commit)
        if not good:
            failed.append(gif)
        print(f"  {tape} -> {gif}: {'PASS' if good else 'FAIL'}")
    if failed:
        raise OutdatedGifsException(failed)
    else:
        print("All GIFs are up to date")


def check(gif_path: str, latest_commit: str) -> bool:
    """Check if the GIF is outdated"""
    latest_gif_commit = run(
        ["git", "log", "-n", "1", "--pretty=format:%H", "--", gif_path]
    )
    return latest_commit == latest_gif_commit


def get_tapes() -> list[str]:
    """Get a list of all tape files"""
    return glob.glob(os.path.join(TAPE_DIR, "*"))


def get_tape_path(tape_name: str) -> str:
    """Get path to a tape file by name"""
    return os.path.join(TAPE_DIR, f"{tape_name}.tape")


def get_gif_path(tape_path: str) -> str:
    """Get path to the GIF that a tape generates"""
    with open(tape_path) as f:
        for line in f:
            m = OUTPUT_REGEX.match(line)
            if m:
                return m.group("path")
    raise ValueError(f"Tape file {tape_path} missing Output declaration")


def run(command: list[str], env: dict[str, str] | None = None) -> str:
    if env is None:
        env = {}
    output = subprocess.check_output(command, env={**os.environ, **env})
    return output.decode().strip()


class OutdatedGifsException(Exception):
    def __init__(self, gifs: list[str]) -> None:
        self.gifs = gifs

    def __str__(self) -> str:

        return f"Some GIFs are outdated: {self.gifs}"


if __name__ == "__main__":
    main()
