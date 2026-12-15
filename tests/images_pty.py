#!/usr/bin/env python3
"""After a program draws an image, lig asks the terminal where its cursor went, and the popup
opens at the prompt below the image, not over it (issue #53). The test is the terminal: it
answers that question as one would after a kitty image 18 rows high.
Run after cargo build --release: python3 tests/images_pty.py."""
import fcntl
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path
from fish_pty import BIN

ROWS, COLS = 40, 120
# Where the terminal's cursor is after the image: the row it ends on, past its columns.
IMAGE_END = (20, 30)
# The prompt comes after `echo` ends that row and `echo done` prints one.
PROMPT_ROW = IMAGE_END[0] + 2


@unittest.skipUnless(shutil.which('bash'), 'bash is required')
class ImagesPty(unittest.TestCase):
    def setUp(self):
        directory = Path(tempfile.mkdtemp(prefix='lig-images-'))
        self.addCleanup(shutil.rmtree, directory, True)
        runtime = directory / 'runtime'
        runtime.mkdir(mode=0o700)
        for name in ['alpha.txt', 'beta.txt', 'gamma.txt']:
            (directory / name).write_text('')
        (directory / '.bashrc').write_text("PS1='img> '\n")
        env = {'HOME': str(directory), 'PATH': str(BIN.parent) + os.pathsep + os.environ['PATH'],
               'TERM': 'xterm-256color', 'SHELL': shutil.which('bash'), 'XDG_RUNTIME_DIR': str(runtime),
               'XDG_CONFIG_HOME': str(directory / 'config'), 'XDG_STATE_HOME': str(directory / 'state')}
        subprocess.run([BIN, 'install', 'bash'], env=env, check=True, capture_output=True)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(directory)
            os.execve(shutil.which('bash'), ['bash', '-i'], env)
        # Closed before the wait: on macOS a process exits only once what it wrote to its
        # terminal is read, and nothing reads it any more.
        self.addCleanup(lambda: (os.kill(self.pid, signal.SIGKILL), os.close(self.fd), os.waitpid(self.pid, 0)))
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack('HHHH', ROWS, COLS, 1200, 800))
        os.kill(self.pid, signal.SIGWINCH)
        self.answer = (1, 1)
        self.queries = 0
        self.output = b''
        self.assertTrue(self.read_until(b'img> '), self.output)

    def read_until(self, needle, timeout=10):
        deadline = time.monotonic() + timeout
        while needle not in self.output and time.monotonic() < deadline:
            self.read(.05)
        return needle in self.output

    def read(self, wait):
        if select.select([self.fd], [], [], wait)[0]:
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            self.output += data
            for _ in range(data.count(b'\x1b[6n')):
                self.queries += 1
                os.write(self.fd, b'\x1b[%d;%dR' % self.answer)

    def settle(self, quiet=.5, timeout=10):
        deadline = time.monotonic() + timeout
        last = len(self.output)
        idle_since = time.monotonic()
        while time.monotonic() < deadline:
            self.read(.05)
            if len(self.output) != last:
                last, idle_since = len(self.output), time.monotonic()
            elif time.monotonic() - idle_since >= quiet:
                return

    def popup_rows(self, command):
        """Run `command`, which draws an image, then type `cat `: the rows the popup is drawn on."""
        self.answer = IMAGE_END
        os.write(self.fd, command + b'; echo; echo done\r')
        self.assertTrue(self.read_until(b'done\r\n'), self.output)
        self.settle()
        self.output = b''
        os.write(self.fd, b'cat ')
        self.assertTrue(self.read_until(b'gamma.txt'), self.output)
        self.settle()
        rows = {int(r) for r, _ in re.findall(rb'\x1b\[(\d+);(\d+)H', self.output)}
        self.assertTrue(rows, self.output)
        return rows

    def check(self, command):
        before = self.queries
        rows = self.popup_rows(command)
        self.assertGreater(self.queries, before, 'lig never asked where the cursor went')
        # Below the prompt, under the image, not over the image.
        self.assertGreaterEqual(min(rows), PROMPT_ROW, (rows, self.output))

    def test_the_popup_opens_below_a_kitty_image(self):
        self.check(b"printf '\\033_Ga=T,f=100,i=7;iVBORw0KGgo=\\033\\\\'")

    def test_a_chunked_kitty_image(self):
        self.check(b"printf '\\033_Ga=T,f=100,m=1;AAAA\\033\\\\\\033_Gm=0;BBBB\\033\\\\'")

    def test_a_sixel_image(self):
        self.check(b"printf '\\033Pq#0;2;0;0;0#0~~@@\\033\\\\'")

    def test_an_iterm_image(self):
        self.check(b"printf '\\033]1337;File=size=4;inline=1:AAAA\\a'")

    def test_transmitting_an_image_asks_nothing(self):
        self.settle()
        before = self.queries
        os.write(self.fd, b"printf '\\033_Ga=t,f=100,i=8;iVBORw0KGgo=\\033\\\\'; echo done\r")
        self.assertTrue(self.read_until(b'done\r\n'), self.output)
        self.settle()
        self.assertEqual(self.queries, before)


if __name__ == '__main__':
    unittest.main()
