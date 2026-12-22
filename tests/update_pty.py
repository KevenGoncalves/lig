#!/usr/bin/env python3
import hashlib
import json
import os
import platform
import pty
import select
import shutil
import signal
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from fish_pty import BIN

NEW = '9.9.9'
TARGETS = {('Linux', 'x86_64'): 'x86_64-unknown-linux-musl', ('Linux', 'aarch64'): 'aarch64-unknown-linux-musl',
           ('Darwin', 'arm64'): 'aarch64-apple-darwin', ('Darwin', 'x86_64'): 'x86_64-apple-darwin'}
TARGET = TARGETS.get((platform.system(), platform.machine()))
ASSETS = 'github.invalid/download'
CURRENT = next(line.split('"')[1] for line in (Path(BIN).parents[2] / 'Cargo.toml').read_text().splitlines()
               if line.startswith('version = '))
PROMPT = b'Update now? [Y/n] '


@unittest.skipUnless(TARGET and shutil.which('bash'), 'a release platform and bash are required')
class UpdatePty(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(prefix='lig-update-'))
        self.addCleanup(shutil.rmtree, self.dir, True)
        (self.dir / 'runtime').mkdir(mode=0o700)
        (self.dir / '.bashrc').write_text("PS1='up> '\n")
        # A lig of its own, for the update to replace.
        (self.dir / 'bin').mkdir()
        self.lig = self.dir / 'bin' / 'lig'
        shutil.copy(BIN, self.lig)
        state = self.dir / 'Library/Application Support' if platform.system() == 'Darwin' else self.dir / 'state'
        self.state = state / 'lig' / 'update.json'
        self.calls = self.dir / 'curl-calls'
        self.make_release()
        self.release(NEW)
        fake = self.dir / 'fake'
        fake.mkdir()
        (fake / 'curl').write_text(f'''#!/bin/sh
echo "$*" >> '{self.calls}'
for arg; do last=$arg; done
case $last in
https://api.github.com/*)
  [ -e '{self.dir}/offline' ] && {{ echo "curl: (6) Could not resolve host" >&2; exit 6; }}
  exec cat '{self.dir}/release.json' ;;
https://{ASSETS}/*)
  file='{self.dir}'/${{last##*/}}
  while [ $# -gt 1 ]; do [ "$1" = -o ] && exec cp "$file" "$2"; shift; done
  exec cat "$file" ;;
esac
echo "curl: unexpected $last" >&2; exit 1
''')
        (fake / 'curl').chmod(0o755)
        self.env = {'HOME': str(self.dir), 'PATH': f"{fake}:{os.environ['PATH']}", 'TERM': 'xterm-256color',
                    'XDG_RUNTIME_DIR': str(self.dir / 'runtime'), 'XDG_STATE_HOME': str(self.dir / 'state'),
                    'XDG_CONFIG_HOME': str(self.dir / 'config')}
        self.pid = None
        self.config('[update]\nmode = "prompt"\n')

    def make_release(self, corrupt=False):
        """lig-9.9.9-<target>.tar.gz: a "new lig" that says it started, with which arguments."""
        name = f'lig-{NEW}-{TARGET}'
        (self.dir / name).mkdir(exist_ok=True)
        new = self.dir / name / 'lig'
        new.write_text(f'''#!/bin/sh
[ "$1" = --version ] && {{ echo "lig {NEW}"; exit 0; }}
echo "new lig {NEW} started: $*"
sleep 5
''')
        new.chmod(0o755)
        archive = self.dir / f'{name}.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            tar.add(self.dir / name, arcname=name)
        digest = '0' * 64 if corrupt else hashlib.sha256(archive.read_bytes()).hexdigest()
        (self.dir / f'{name}.tar.gz.sha256').write_text(f'{digest}  {name}.tar.gz\n')

    def release(self, version):
        """What the fake GitHub API says the latest release is."""
        name = f'lig-{NEW}-{TARGET}.tar.gz'
        assets = [{'name': f, 'browser_download_url': f'https://{ASSETS}/{f}'} for f in [name, f'{name}.sha256']]
        (self.dir / 'release.json').write_text(json.dumps({'tag_name': f'v{version}', 'assets': assets}))

    def config(self, text):
        (self.dir / 'config' / 'lig').mkdir(parents=True, exist_ok=True)
        (self.dir / 'config' / 'lig' / 'config.toml').write_text(text)

    def found(self, version, checked=None):
        """As if the background check had found `version`."""
        self.state.parent.mkdir(parents=True, exist_ok=True)
        self.state.write_text(json.dumps({'checked': checked or int(time.time()), 'available': version}))

    def read_state(self):
        return json.loads(self.state.read_text())

    def start(self, extra_env=None):
        self.output = b''
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.execve(self.lig, [str(self.lig), 'shell', '--shell', shutil.which('bash')],
                      {**self.env, **(extra_env or {})})
        self.addCleanup(self.stop)

    def stop(self):
        if self.pid:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.close(self.fd)
            os.waitpid(self.pid, 0)
            self.pid = None

    def read_until(self, needle, timeout=15):
        deadline = time.monotonic() + timeout
        while needle not in self.output and time.monotonic() < deadline:
            if select.select([self.fd], [], [], .05)[0]:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    break
                self.output += data
                # Answer cursor position queries, as a terminal would.
                if b'\x1b[6n' in data:
                    os.write(self.fd, b'\x1b[1;1R')
        return needle in self.output

    def wait_for(self, check, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            try:
                if check():
                    return True
            except (OSError, ValueError):
                pass
            time.sleep(.05)
        return False

    def api_calls(self):
        return sum('api.github.com' in line for line in self.calls.read_text().splitlines()) \
            if self.calls.exists() else 0

    # The background check

    def test_a_fresh_install_checks_and_keeps_the_newer_release(self):
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output, 'nothing was found yet')
        self.assertTrue(self.wait_for(lambda: self.read_state()['available'] == NEW))
        self.assertGreater(self.read_state()['checked'], time.time() - 60)
        self.assertEqual(self.api_calls(), 1)

    def test_the_latest_release_being_this_one_keeps_nothing(self):
        self.release(CURRENT)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertTrue(self.wait_for(lambda: self.api_calls() == 1 and self.read_state()['checked'] > 0))
        self.assertTrue(self.wait_for(lambda: self.read_state()['available'] is None))

    def test_no_check_before_days_have_passed(self):
        self.found(None)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)

    def test_a_check_is_due_after_days(self):
        self.found(None, checked=int(time.time()) - 8 * 24 * 3600)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertTrue(self.wait_for(lambda: self.read_state()['available'] == NEW))

    def test_offline_the_next_terminal_tries_again(self):
        (self.dir / 'offline').touch()
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertTrue(self.wait_for(lambda: self.api_calls() == 1))
        # The check gives its turn back: not marked as done.
        self.assertTrue(self.wait_for(lambda: self.read_state() == {'checked': 0, 'available': None}))

    def test_a_terminal_closed_during_the_check_doesnt_put_it_off(self):
        curl = self.dir / 'fake' / 'curl'
        curl.write_text(curl.read_text().replace('#!/bin/sh\n', '#!/bin/sh\nsleep 5\n', 1))
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertTrue(self.wait_for(lambda: self.read_state()['checked'] > 0))
        self.stop()
        # Due again within the hour, not in a week.
        self.assertLess(self.read_state()['checked'], time.time() - 7 * 24 * 3600 + 3600)

    # The question

    def test_no_skips_it_and_starts_this_lig(self):
        self.found(NEW)
        before = self.lig.read_bytes()
        self.start()
        self.assertTrue(self.read_until(PROMPT), self.output)
        self.assertIn(f'lig: {CURRENT} → {NEW} is ready. Update now? [Y/n] '.encode(), self.output)
        os.write(self.fd, b'n')
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertIn(b'n\r\nlig: not now; `lig update` installs it when you want', self.output)
        self.assertEqual(self.lig.read_bytes(), before)
        self.assertIsNone(self.read_state()['available'])
        self.stop()
        # Asked once: the next terminal goes straight to its shell.
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)

    def test_ctrl_c_is_a_no_not_the_end_of_lig(self):
        self.found(NEW)
        self.start()
        self.assertTrue(self.read_until(PROMPT), self.output)
        os.write(self.fd, b'\x03')
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertIn(b'lig: not now', self.output)

    def test_keys_typed_before_the_question_dont_answer_it(self):
        self.found(NEW)
        self.start()
        os.write(self.fd, b'y')  # Typed ahead, while lig is starting.
        time.sleep(.3)
        self.assertTrue(self.read_until(PROMPT), self.output)
        time.sleep(.3)
        self.assertNotIn(b'downloading', self.output)
        os.write(self.fd, b'n')
        self.assertTrue(self.read_until(b'up> '), self.output)

    def test_enter_installs_it_and_the_terminal_goes_on_with_it(self):
        self.found(NEW)
        self.start()
        self.assertTrue(self.read_until(PROMPT), self.output)
        os.write(self.fd, b'\r')
        self.assertTrue(self.read_until(b'new lig 9.9.9 started'), self.output)
        self.assertIn(f'lig: downloading lig-{NEW}-{TARGET}.tar.gz'.encode(), self.output)
        self.assertIn(f'lig: updated {CURRENT} → {NEW}'.encode(), self.output)
        # The new lig runs in its place, with the same arguments.
        self.assertTrue(self.read_until(f"started: shell --shell {shutil.which('bash')}".encode()), self.output)
        self.assertIn(b'echo "new lig', self.lig.read_bytes())
        self.assertFalse(list(self.lig.parent.glob('.lig-update-*')), 'the download folder is removed')

    def test_y_installs_it_too(self):
        self.found(NEW)
        self.start()
        self.assertTrue(self.read_until(PROMPT), self.output)
        os.write(self.fd, b'y')
        self.assertTrue(self.read_until(b'new lig 9.9.9 started'), self.output)

    def test_a_failed_update_starts_this_lig(self):
        self.make_release(corrupt=True)
        self.found(NEW)
        before = self.lig.read_bytes()
        self.start()
        self.assertTrue(self.read_until(PROMPT), self.output)
        os.write(self.fd, b'y')
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertIn(b"lig: the update failed: the download doesn't match its checksum", self.output)
        self.assertIn(f'lig: starting {CURRENT}; `lig update` tries again'.encode(), self.output)
        self.assertEqual(self.lig.read_bytes(), before)

    def test_a_release_installed_meanwhile_isnt_asked_about(self):
        self.found(CURRENT)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)
        self.assertIsNone(self.read_state()['available'])

    # Settings

    def test_reminder_mode_only_tells(self):
        self.config('[update]\nmode = "reminder"\n')
        self.found(NEW)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertIn(f'lig: {NEW} is available (you have {CURRENT}); run `lig update` to install it'.encode(),
                      self.output)
        self.assertNotIn(PROMPT, self.output)

    def test_by_default_it_neither_checks_nor_asks(self):
        (self.dir / 'config' / 'lig' / 'config.toml').unlink()
        self.found(NEW, checked=1)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)
        self.assertEqual(self.read_state()['available'], NEW)

    def test_off_neither_checks_nor_asks(self):
        self.config('[update]\nmode = "off"\n')
        self.found(NEW, checked=1)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)
        self.assertEqual(self.read_state()['available'], NEW)

    def test_an_unknown_mode_neither_checks_nor_asks(self):
        self.config('[update]\nmode = "none"\n')
        self.found(NEW, checked=1)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)

    def test_days_sets_how_often(self):
        self.config('[update]\nmode = "prompt"\ndays = 30\n')
        self.found(None, checked=int(time.time()) - 8 * 24 * 3600)
        self.start()
        self.assertTrue(self.read_until(b'up> '), self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)

    def test_ci_neither_checks_nor_asks(self):
        self.found(NEW, checked=1)
        self.start({'CI': 'true'})
        self.assertTrue(self.read_until(b'up> '), self.output)
        self.assertNotIn(PROMPT, self.output)
        time.sleep(1)
        self.assertEqual(self.api_calls(), 0)


if __name__ == '__main__':
    unittest.main(verbosity=2)
