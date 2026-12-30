#!/usr/bin/env python3
"""Runs the ClickHouse Cloud tests (src/db/clickhouse_driver/tests/cloud.rs) on a service of your
own, and deletes what they made there. `task clickhouse-cloud-test` runs it.

  scripts/clickhouse-cloud-test.py [login file] [service]

The login file is target/clickhouse-api-key-intg-test-otto.txt unless you name another. It has a
line for each of these:

  CLICKHOUSE_CLOUD_API_KEY=…       from ClickHouse Cloud's API keys page; it's only read with,
  CLICKHOUSE_CLOUD_API_SECRET=…    to find the service's address
  CLICKHOUSE_CLOUD_USER=…          the service's own login
  CLICKHOUSE_CLOUD_PASSWORD=…

The service is "My first service" unless you name another. The tests make databases of their own
there, and nothing else is touched. They take about a minute, and wake the service if it's asleep.

Without the file, or when a test couldn't run, it says so and fails. A login that's refused is
tried once only. Nothing secret is printed.
"""
import base64
import json
import os
import re
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FILE = os.path.join(ROOT, "target", "clickhouse-api-key-intg-test-otto.txt")
SERVICE = "My first service"
NEEDED = ["CLICKHOUSE_CLOUD_" + name for name in ("API_KEY", "API_SECRET", "USER", "PASSWORD")]

TESTS = "db::clickhouse_driver::tests::cloud::"
CONNECTS = TESTS + "it_s_connected_to_even_when_it_s_asleep"

# What `made` in cloud.rs names, and what `own` puts after it. The one that finds queries can't
# find itself: what's in it isn't a mark.
DATABASES = "match(name, '^ottosql_cloud_[a-z]+_[0-9a-f]{32}$')"
QUERIES = "match(query, '-- ottosql_cloud_mark_[0-9a-f]{32}$')"


def stop(why):
    sys.exit(f"clickhouse-cloud-test: {why}")


def login(path):
    try:
        with open(path, encoding="utf-8") as file:
            lines = file.read().splitlines()
    except FileNotFoundError:
        stop(f"there's no login file at {path}, so nothing was tested.\n"
             f"It needs a line NAME=value for each of {', '.join(NEEDED)}.")
    except OSError as error:
        stop(f"the login file can't be read, so nothing was tested: {error}")
    pairs = (line.split("=", 1) for line in lines if "=" in line)
    found = {name.strip(): value.strip().strip("\"'") for name, value in pairs}
    missing = [name for name in NEEDED if not found.get(name)]
    if missing:
        stop(f"{path} has no {', '.join(missing)}, so nothing was tested.")
    return found


def basic(user, password):
    return "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()


def service(found, name):
    """Its address, and whether it was awake."""
    key = basic(found["CLICKHOUSE_CLOUD_API_KEY"], found["CLICKHOUSE_CLOUD_API_SECRET"])

    def get(path):
        asked = urllib.request.Request("https://api.clickhouse.cloud/v1" + path, method="GET",
                                       headers={"Authorization": key, "User-Agent": "clickhouse-cloud-test"})
        try:
            with urllib.request.urlopen(asked, timeout=30) as answer:
                return json.load(answer)["result"]
        except urllib.error.HTTPError as error:
            stop(f"ClickHouse Cloud's API answered {error.code} to the key in the login file.")
        except (OSError, ValueError, KeyError) as error:
            stop(f"ClickHouse Cloud's API couldn't be asked: {error}")

    every = [it for of in get("/organizations") for it in get(f"/organizations/{of['id']}/services")]
    named = [it for it in every if it["name"] == name]
    if len(named) != 1:
        stop(f"there are {len(named)} services called “{name}” in that account.")
    https = [end for end in named[0]["endpoints"] if end["protocol"] == "https"]
    if not https:
        stop(f"“{name}” has no address for HTTPS.")
    return https[0]["host"], int(https[0]["port"]), named[0]["state"] == "running"


class There:
    """The service itself, to clean up on."""

    def __init__(self, host, port, found):
        self.at = f"https://{host}:{port}/"
        self.who = basic(found["CLICKHOUSE_CLOUD_USER"], found["CLICKHOUSE_CLOUD_PASSWORD"])

    def ask(self, sql):
        asked = urllib.request.Request(self.at, data=sql.encode(), method="POST",
                                       headers={"Authorization": self.who})
        try:
            with urllib.request.urlopen(asked, timeout=20) as answer:
                return answer.read().decode().splitlines()
        except urllib.error.HTTPError as error:
            raise OSError(error.read().decode(errors="replace")[:300]) from None

    def left(self):
        databases = self.ask(f"SELECT name FROM system.databases WHERE {DATABASES}")
        running = self.ask("SELECT query_id FROM clusterAllReplicas('default', system.processes) "
                           f"WHERE {QUERIES}")
        return databases, running

    def clean(self):
        """Ends and deletes what's left of the tests. Whether nothing is, then."""
        # What was sent just before the tests were stopped gets there first.
        time.sleep(1)
        for _ in range(10):
            databases, running = self.left()
            if not databases and not running:
                print("Nothing of the tests is left there.")
                return True
            if running:
                print(f"Ending {len(running)} queries the tests left running.")
                self.ask(f"KILL QUERY ON CLUSTER default WHERE {QUERIES} ASYNC")
            for name in databases:
                # Not SYNC, which can take minutes there.
                print(f"Deleting {name}, which the tests left.")
                self.ask(f"DROP DATABASE IF EXISTS {name}")
            time.sleep(1)
        print(f"STILL THERE: {', '.join(databases)}; {len(running)} queries running.")
        return False


def cargo(env, *args):
    """What it printed, which is shown as it comes, and whether it went well."""
    ran = subprocess.Popen(["cargo", "test", "--lib", *args], cwd=ROOT, env=env, text=True,
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
    said = []
    try:
        for line in ran.stdout:
            print(line, end="", flush=True)
            said.append(line)
        return "".join(said), ran.wait() == 0
    finally:
        # When this is stopped halfway: nothing of the tests goes on while it cleans up. Cargo and
        # the tests it runs are a group of their own, as ending cargo alone leaves them running.
        if ran.poll() is None:
            os.killpg(ran.pid, signal.SIGKILL)
            ran.wait()


def passed(said):
    """How many did, none of them by skipping."""
    if "not set; skipping" in said:
        return 0
    return sum(int(n) for n in re.findall(r"^test result: ok\. (\d+) passed", said, re.M))


def main():
    if len(sys.argv) > 3 or "-h" in sys.argv or "--help" in sys.argv:
        sys.exit(__doc__)
    path, name = (sys.argv[1:] + [FILE, SERVICE][len(sys.argv) - 1:])
    found = login(path)
    # Stopped by another program is as stopped by hand: it still cleans up.
    signal.signal(signal.SIGTERM, signal.default_int_handler)

    # Before the service is woken: it stays awake for 15 minutes, and that costs.
    env = dict(os.environ)
    if not cargo(env, "--no-run")[1]:
        stop("the tests don't build.")
    host, port, awake = service(found, name)
    print(f"“{name}” is {'awake' if awake else 'asleep; connecting wakes it'}.")
    login_there = f"{found['CLICKHOUSE_CLOUD_USER']}:{found['CLICKHOUSE_CLOUD_PASSWORD']}"
    env["OTTOSQL_TEST_CLICKHOUSE_CLOUD"] = f"{login_there}@{host}:{port}/default"
    env["OTTOSQL_TEST_CLICKHOUSE_CLOUD_HOST"] = host

    # By itself first: a login that's refused is then tried once, and not by every test.
    said, well = cargo(env, CONNECTS, "--", "--exact", "--nocapture")
    if not well or passed(said) != 1:
        stop("OttoSQL couldn't connect to it, so nothing else was tried.")
    there, clean = There(host, port, found), False
    try:
        said, well = cargo(env, TESTS, "--", "--nocapture")
    finally:
        # A second Ctrl-C doesn't cut this short.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            clean = there.clean()
        except OSError as error:
            print(f"What the tests made there couldn't be deleted: {error}")
    count = passed(said)
    if not well:
        stop("not every test passed.")
    if count == 0:
        stop("no test ran.")
    if not clean:
        stop("the tests passed, but left something there.")
    print(f"All {count} ClickHouse Cloud tests passed on “{name}”.")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        stop("stopped.")
