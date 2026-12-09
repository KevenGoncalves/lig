#!/usr/bin/env python3
"""lig ends with its shell, even when a program the shell left running in the background still
holds the terminal, so its output never reaches end of file (issue #83). Run after
cargo build --release: python3 tests/exit_pty.py."""
import os
import pty
import select
import shutil
import signal
import tempfile
import time
import unittest
from pathlib import Path
from fish_pty import BIN

SHELLS = {name: shutil.which(name) for name in ['bash', 'zsh']}


class Exit(unittest.TestCase):
    def start(self, shell):
        if not SHELLS[shell]:
            self.skipTest(f'{shell} is unavailable')
        home = tempfile.mkdtemp(prefix='lig-exit-')
        self.addCleanup(shutil.rmtree, home, True)
        env = {'HOME': home, 'PATH': os.environ['PATH'], 'TERM': 'xterm-256color', 'ZDOTDIR': home,
               'XDG_CONFIG_HOME': f'{home}/config', 'XDG_DATA_HOME': f'{home}/data',
               'XDG_STATE_HOME': f'{home}/state', 'XDG_RUNTIME_DIR': home}
        rc = '.zshrc' if shell == 'zsh' else '.bashrc'
        with open(f'{home}/{rc}', 'w') as f:
            f.write("PS1='ex> '\nPROMPT='ex> '\n")
        # Ubuntu's /etc/zsh/zshrc runs compinit, which may stop to ask about the directories.
        Path(home, '.zshenv').write_text('skip_global_compinit=1\n')
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(home)
            os.execve(str(BIN), [str(BIN), 'shell', '--shell', SHELLS[shell]], env)
        self.status = None
        self.output = b''
        self.addCleanup(self.stop)
        self.addCleanup(self.stop_background, f'{home}/bg')

    def stop(self):
        if self.status is None:
            os.kill(self.pid, signal.SIGKILL)
            os.close(self.fd)
            os.waitpid(self.pid, 0)
        else:
            os.close(self.fd)

    @staticmethod
    def stop_background(path):
        try:
            os.kill(int(Path(path).read_text()), signal.SIGKILL)
        except (OSError, ValueError):
            pass

    def read_until(self, found, timeout):
        deadline = time.monotonic() + timeout
        while not found() and time.monotonic() < deadline:
            if self.status is None:
                pid, status = os.waitpid(self.pid, os.WNOHANG)
                if pid:
                    self.status = os.waitstatus_to_exitcode(status)
            if select.select([self.fd], [], [], .05)[0]:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    data = b''
                self.output += data
                for _ in range(data.count(b'\x1b[6n')):
                    os.write(self.fd, b'\x1b[1;1R')
        return found()

    def check(self, shell):
        self.start(shell)
        self.assertTrue(self.read_until(lambda: b'ex> ' in self.output, 10), self.output)
        # The background program keeps the terminal open after the shell exits.
        os.write(self.fd, b'sleep 60 & echo $! >bg; disown; echo by""e; exit 3\r')
        self.assertTrue(self.read_until(lambda: self.status is not None, 5), self.output)
        # lig reaped the shell and passed its exit code on, after its last output.
        self.assertEqual(self.status, 3)
        self.assertIn(b'bye', self.output)

    def test_bash_ends_lig_with_a_program_left_in_the_background(self):
        self.check('bash')

    def test_zsh_ends_lig_with_a_program_left_in_the_background(self):
        self.check('zsh')


if __name__ == '__main__':
    unittest.main(verbosity=2)
