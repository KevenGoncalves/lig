#!/usr/bin/env python3
"""Filesystem previews through Lig's real Zsh PTY and a private tmux screen."""

import base64
import fcntl
import io
import json
import os
import re
import shlex
import shutil
import signal
import struct
import subprocess
import tarfile
import tempfile
import termios
import time
import tomllib
import unittest
import zipfile
import zlib
from pathlib import Path
from unittest.mock import patch

from fish_pty import BIN, Fish

ZSH = os.environ.get('LIG_TEST_ZSH') or shutil.which('zsh')
MARKS = [f'ROW_{n:02d}' for n in range(1, 31)]


def png(width=4, height=4, pixels=None):
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    if pixels is None:
        pixels = b'\xff\x00\x99' * (width * height)
    stride = width * 3
    rows = b''.join(b'\0' + pixels[i:i + stride] for i in range(0, len(pixels), stride))
    return (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(rows)) + chunk(b'IEND', b''))


def wait_pattern(term, pattern, start):
    term.wait_for(lambda: re.search(pattern, term.output[start:]))
    return re.search(pattern, term.output[start:])


def with_external_providers(config):
    # Exercise the pane with explicit external tools rather than native renderers.
    if not re.search(r'(?m)^\[preview\.text\]\s*$', config):
        config += r"""
[preview.text]
backend = 'shell'
script = '''awk '{printf "%2d %s\n", NR, $0}' "$LIG_PREVIEW_FILE"'''
"""
    if not re.search(r'(?m)^\[preview\.directory\]\s*$', config):
        config += "\n[preview.directory]\nbackend = 'shell'\nscript = 'cd \"$LIG_PREVIEW_FILE\" && ls -R'\n"
    return config


def generated_git_provider():
    generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
    return re.search(r'(?ms)^\[preview\.git\]\n.*?(?=^\[|\Z)', generated)[0]


@unittest.skipUnless(ZSH, 'zsh is required')
class PreviewPTY(unittest.TestCase):
    def shell(self, config='', after_config='', terminal='', terminal_type='xterm-256color'):
        with patch.dict(os.environ, {'TERM_PROGRAM': terminal, 'COLORTERM': 'truecolor'}):
            for name in ('TMUX', 'TMUX_PANE', 'STY', 'ZELLIJ'):
                os.environ.pop(name, None)
            for name in list(os.environ):
                if name.startswith('GHOSTTY_'):
                    os.environ.pop(name, None)
            term = Fish(wrapped=True, shell=ZSH, after_config='cd "$HOME"\n' + after_config, lig_config=with_external_providers(config),
                        terminal_type=terminal_type)
        self.addCleanup(lambda: self.assertEqual(term.close(17), 17))
        return term

    @unittest.skipUnless(shutil.which('chafa'), 'chafa is required')
    def test_real_chafa_image_preview_renders_ansi_symbols(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated, count = re.subn(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        self.assertEqual(count, 1)
        term = self.shell(generated)
        pixels = bytes([255, 0, 0, 0, 0, 255] * 8)
        (term.home / 'picture-a.png').write_bytes(png(4, 4, pixels))
        start = len(term.output)
        term.send('cat picture-')
        term.wait_for(lambda: b'\xe2\x96\x8d' in term.output[start:] or b'\xe2\x96\x8b' in term.output[start:])
        self.assertNotIn(b'Content unavailable', term.plain(start))
        self.assertRegex(term.output[start:], rb'\x1b\[[0-9;]*38;2;')

    @unittest.skipUnless(shutil.which('chafa'), 'chafa is required')
    def test_real_chafa_graphics_protocols_reach_the_terminal(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated, count = re.subn(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        self.assertEqual(count, 1)
        for terminal, env, sequence in (
            ('', {'KITTY_WINDOW_ID': '1'}, b'\x1b_G'),
            ('iTerm.app', {}, b'\x1b]1337;File='),
        ):
            with self.subTest(terminal=terminal or 'kitty'), patch.dict(os.environ, env):
                term = self.shell(generated, terminal=terminal,
                                  terminal_type='xterm-256color' if terminal else 'xterm-kitty')
                (term.home / 'picture-a.png').write_bytes(png())
                start = len(term.output)
                term.send('cat picture-')
                term.wait_for(lambda: sequence in term.output[start:])
                output = term.output[start:]
                image_at = output.index(sequence)
                saved_at = output.rfind(b'\x1b[s', 0, image_at)
                self.assertGreaterEqual(saved_at, 0)
                frame_moves = list(re.finditer(rb'\x1b\[(\d+);(\d+)H', output[:saved_at]))
                image_move = re.search(rb'\x1b\[(\d+);(\d+)H', output[saved_at:image_at])
                self.assertIsNotNone(image_move)
                bottom = frame_moves[-1]
                border = output[bottom.end():saved_at]
                image_row, image_col = map(int, image_move.groups())
                bottom_row, frame_col = map(int, bottom.groups())
                header = output[image_at:output.find(b';', image_at + len(sequence))]
                if terminal:
                    header = output[image_at:output.find(b':', image_at)]
                    width = int(re.search(rb'width=(\d+)', header).group(1))
                    height = int(re.search(rb'height=(\d+)', header).group(1))
                else:
                    header = output[image_at:output.find(b'\x1b\\', image_at)]
                    width = int(re.search(rb'(?:^|,)c=(\d+)', header).group(1))
                    height = int(re.search(rb'(?:^|,)r=(\d+)', header).group(1))
                self.assertEqual(image_col, frame_col + 1)
                self.assertLessEqual(width, border.count('─'.encode()))
                self.assertLessEqual(height, bottom_row - image_row)
                before_close = len(term.output)
                term.send(b'\x1b')
                if not terminal:
                    term.wait_for(lambda: b'\x1b_Ga=d,d=I,i=' in term.output[before_close:])

    @unittest.skipUnless(shutil.which('chafa'), 'chafa is required')
    def test_graphics_output_limit_retries_with_symbols(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated = re.sub(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        generated = re.sub(r'(?m)^graphics_max_bytes = \d+$', 'graphics_max_bytes = 4096', generated, count=1)
        with patch.dict(os.environ, {'KITTY_WINDOW_ID': '1'}):
            term = self.shell(generated, terminal_type='xterm-kitty')
            pixels = bytes([255, 0, 0, 0, 0, 255] * 8)
            (term.home / 'picture-a.png').write_bytes(png(4, 4, pixels))
            start = len(term.output)
            term.send('cat picture-')
            term.wait_for(lambda: b'\xe2\x96\x8d' in term.output[start:] or b'\xe2\x96\x8b' in term.output[start:])
            self.assertNotIn(b'\x1b_Ga=T', term.output[start:])

    @unittest.skipUnless(shutil.which('chafa'), 'chafa is required')
    def test_graphics_above_text_limit_keeps_pixel_output(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated = re.sub(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        generated = re.sub(r'(?m)^min_height = \d+$', 'min_height = 18', generated, count=1)
        generated = re.sub(r'(?m)^adaptive_size = true$', 'adaptive_size = false', generated, count=1)
        generated = re.sub(r'(?m)^max_bytes = \d+$', 'max_bytes = 4096', generated, count=1)
        pixels = bytes(v for y in range(600) for x in range(600) for v in (x % 256, y % 256, (x + y) % 256))
        with patch.dict(os.environ, {'KITTY_WINDOW_ID': '1'}):
            term = self.shell(generated, terminal_type='xterm-kitty')
            (term.home / 'picture-a.png').write_bytes(png(600, 600, pixels))
            start = len(term.output)
            term.send('cat picture-')
            def large_image():
                match = re.search(rb'\x1b_Ga=T.*?\x1b_Gm=0', term.output[start:], re.S)
                return match is not None and len(match.group()) > 4096
            term.wait_for(large_image)

    @unittest.skipUnless(shutil.which('7zz') or shutil.which('7z'), '7-Zip is required')
    def test_archive_preview_shows_summary_and_paths(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated = re.sub(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        generated = re.sub(r'(?m)^min_height = \d+$', 'min_height = 15', generated, count=1)
        generated = re.sub(r'(?m)^adaptive_size = true$', 'adaptive_size = false', generated, count=1)
        term = self.shell(generated)
        with zipfile.ZipFile(term.home / 'bundle-a.zip', 'w', compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr('dir/sub/file.txt', 'hello ' * 100)
            archive.writestr('dir/other.txt', 'other ' * 100)
        script = tomllib.loads(generated)['preview']['archive']['script']
        env = dict(os.environ, LIG_PREVIEW_FILE=str(term.home / 'bundle-a.zip'))
        output = subprocess.run(['sh', '-c', script], env=env, check=True, capture_output=True, text=True).stdout
        tool = shutil.which('7zz') or shutil.which('7z')
        raw = subprocess.run([tool, 'l', '-bd', '-p-', '--', env['LIG_PREVIEW_FILE']],
                             check=True, capture_output=True, text=True).stdout
        expected = raw[raw.index('Path = '):].splitlines()
        expected[0] = 'Path = bundle-a.zip'
        self.assertEqual(output, '\n'.join(expected).rstrip('\n') + '\n')
        self.assertTrue(output.startswith('Path = bundle-a.zip\n'))
        self.assertIn('Compressed  Name', output)
        self.assertNotIn('Scanning the drive', output)
        self.assertIn('dir/sub/file.txt', output)
        self.assertIn('600', output)
        start = len(term.output)
        term.send('cat bundle-')
        term.wait_text('Type = zip', start)

    @unittest.skipUnless(shutil.which('7zz') or shutil.which('7z'), '7-Zip is required')
    def test_compressed_tar_preview_shows_outer_member(self):
        generated = subprocess.run([BIN, 'config', 'default'], check=True, capture_output=True, text=True).stdout
        generated = re.sub(r'(?m)^enabled = false$', 'enabled = true', generated, count=1)
        generated = re.sub(r'(?m)^min_height = \d+$', 'min_height = 15', generated, count=1)
        generated = re.sub(r'(?m)^adaptive_size = true$', 'adaptive_size = false', generated, count=1)
        term = self.shell(generated)
        with tarfile.open(term.home / 'bundle-a.tar.gz', 'w:gz') as archive:
            data = b'tar member data'
            entry = tarfile.TarInfo('folder/nested/data.txt')
            entry.size = len(data)
            archive.addfile(entry, io.BytesIO(data))
        script = tomllib.loads(generated)['preview']['archive']['script']
        env = dict(os.environ, LIG_PREVIEW_FILE=str(term.home / 'bundle-a.tar.gz'))
        output = subprocess.run(['sh', '-c', script], env=env, check=True, capture_output=True, text=True).stdout
        self.assertIn('bundle-a.tar', output)
        self.assertNotIn('data.txt', output)
        start = len(term.output)
        term.send('cat bundle-')
        term.wait_text('Type = gzip', start)

    @unittest.skipUnless(shutil.which('git') and shutil.which('delta'), 'git and delta are required')
    def test_real_git_delta_preview(self):
        term = self.shell('''[preview]
enabled = true
min_height = 10
adaptive_size = false
''' + generated_git_provider())
        def git(*args):
            subprocess.run(['git', *args], cwd=term.home, check=True, capture_output=True)
        git('init', '-q')
        git('config', 'user.name', 'Preview Test')
        git('config', 'user.email', 'preview@example.invalid')
        git('config', 'delta.file-modified-label', 'DELTA_FORMATTED')
        git('config', 'delta.file-style', 'blue')
        file = term.home / 'pick-change.txt'
        file.write_text('old marker\n')
        git('add', '--', file.name)
        git('commit', '-qm', 'base')
        file.write_text('NEW_DELTA_MARKER\n')
        start = len(term.output)
        term.send('git add pick-')
        term.wait_text('DELTA_FORMATTED', start)
        term.wait_text('old marker', start)
        term.send(b'\x1b[6~')
        term.wait_text('NEW_DELTA_MARKER', start)

    @unittest.skipUnless(shutil.which('git'), 'git is required')
    def test_external_git_provider_compares_only_supported_sources(self):
        provider = re.sub(r'(?m)^formatter = .*\n', '', generated_git_provider())
        term = self.shell('[preview]\nenabled = true\nadaptive_size = false\nmin_height = 12\n' + provider)

        def git(*args):
            subprocess.run(['git', *args], cwd=term.home, check=True, capture_output=True)

        git('init', '-q')
        git('config', 'user.name', 'Preview Test')
        git('config', 'user.email', 'preview@example.invalid')
        file = term.home / 'pick changes.txt'
        staged = term.home / 'staged only.txt'
        file.write_text('HEAD_MARKER\n')
        staged.write_text('STAGED_BASE\n')
        git('add', '--', file.name, staged.name)
        git('commit', '-qm', 'base')
        file.write_text('INDEX_MARKER\n')
        staged.write_text('STAGED_MARKER\n')
        git('add', '--', file.name, staged.name)
        file.write_text('WORKTREE_MARKER\n')
        (term.home / 'untracked file.txt').write_text('UNTRACKED_MARKER\n')

        for command, marker, absent in [
            ('git diff -- pick', '-INDEX_MARKER', 'HEAD_MARKER'),
            ('git diff --cached -- pick', '-HEAD_MARKER', 'WORKTREE_MARKER'),
            ('git diff --cached -- staged', '+STAGED_MARKER', 'No changes to preview'),
            ('git diff HEAD -- pick', ' 1 WORKTREE_MARKER', 'INDEX_MARKER'),
            ('git add untracked', '+UNTRACKED_MARKER', 'No changes to preview'),
        ]:
            with self.subTest(command=command):
                start = len(term.output)
                term.send(command)
                term.wait_text(marker, start)
                self.assertNotIn(absent.encode(), term.plain(start))
                term.send(b'\x03')

    def test_disabled_preserves_popup_and_does_not_execute_backend(self):
        term = self.shell(
            """[preview]
enabled = false
[preview.text]
backend = "shell"
script = "touch unexpected; printf EXTERNAL"
"""
        )
        (term.home / 'sample-a.txt').write_text('NATIVE_CONTENT')
        (term.home / 'sample-b.txt').write_text('NATIVE_CONTENT')
        start = len(term.output)
        term.send('cat sample-')
        term.wait_popup('sample-a.txt', start)
        term.send(b'\t\r')
        self.assertEqual(term.buffer(), 'cat sample-b.txt')
        self.assertNotIn(b'EXTERNAL', term.plain(start))
        self.assertNotIn(b'\x1b[?1006h', term.output[start:])
        self.assertFalse((term.home / 'unexpected').exists())

    def test_external_directory_preview_refreshes_nested_changes(self):
        term = self.shell('''[preview]
enabled = true
[preview.directory]
backend = "shell"
script = 'for path in "$LIG_PREVIEW_FILE"/nested/*; do printf "%s\\n" "${path##*/}"; done'
''')
        root = term.home / 'folder-a'
        (root / 'nested').mkdir(parents=True)
        (root / 'nested' / 'old-marker').touch()
        start = len(term.output)
        term.send('cd folder-')
        term.wait_text('old-marker', start)
        stamp = root.stat().st_mtime_ns
        (root / 'nested' / 'new-marker').touch()
        self.assertEqual(root.stat().st_mtime_ns, stamp)
        term.wait_text('new-marker', start)

    def test_failed_external_provider_does_not_render_file_natively(self):
        term = self.shell('''[preview]
enabled = true
[preview.text]
backend = "shell"
script = 'exit 1'
fallback = "native"
''')
        (term.home / 'sample-a.txt').write_text('MUST_NOT_RENDER_NATIVELY')
        start = len(term.output)
        term.send('cat sample-')
        term.wait_text('External preview unavailable', start)
        self.assertNotIn(b'MUST_NOT_RENDER_NATIVELY', term.plain(start))

    def test_inline_scroll_selection_toggle_and_mouse_restore(self):
        term = self.shell(
            """[preview]
enabled = true
min_height = 8
"""
        )
        (term.home / 'sample-a.txt').write_text('\n'.join(MARKS))
        (term.home / 'sample-b.txt').write_text('OTHER_FILE')
        start = len(term.output)
        term.send('cat sample-')
        term.wait_text('ROW_01', start)
        self.assertIn(b' 1 ROW_01', term.plain(start))
        header = list(re.finditer(rb'\x1b\[(\d+);(\d+)H(?:(?!\x1b\[\d+;\d+H).){0,160}'
                                  + b'\xe2\x95\xad' + rb'.{0,40}sample-a\.tx', term.output[start:]))
        self.assertTrue(header, term.output[start:])
        row, col = (int(v) for v in header[-1].groups())
        start = len(term.output)
        term.send(f'\x1b[<65;{col + 1};{row + 2}M')
        term.wait_text('ROW_09', start)
        self.assertIn(b' 4 ROW_04', term.plain(start))
        start = len(term.output)
        term.send(b'\x1b[6~')
        term.wait_text('ROW_14', start)
        start = len(term.output)
        term.send(b'\t')
        term.wait_text('OTHER_FILE', start)
        start = len(term.output)
        term.send(b'\x1bp')
        term.wait_for(lambda: b'\x1b[?1006l' in term.output[start:])
        self.assertNotIn(b'OTHER_FILE', term.plain(start))
        term.send(b'\r')
        self.assertEqual(term.buffer(), 'cat sample-b.txt')

    def test_media_category_and_extension_overrides(self):
        term = self.shell(
            """[preview]
enabled = true
[preview.media]
backend = "command"
command = ["printf", "MEDIA_CATEGORY"]
[preview.rules.mp4]
backend = "command"
command = ["printf", "MEDIA_EXTENSION"]
"""
        )
        (term.home / 'media-a.flac').write_bytes(b'fLaC')
        (term.home / 'media-b.mp4').write_bytes(b'\0\0\0\x18ftypisom')
        before = len(term.output)
        term.send('cat media-')
        term.wait_text('MEDIA_CATEGORY', before)
        before = len(term.output)
        term.send(b'\t')
        term.wait_text('MEDIA_EXTENSION', before)

    def test_configured_command_and_shell_use_real_viewport(self):
        term = self.shell(
            """[preview]
enabled = true
min_height = 8
[preview.text]
backend = "command"
command = ["printf", "%s %s", "ARGS", "{width}x{height}"]
[preview.rules.log]
backend = "shell"
script = 'printf "SHELL:%s:%s" "$LIG_PREVIEW_EXT" "$LIG_PREVIEW_HEIGHT"'
"""
        )
        (term.home / 'sample-a.txt').touch()
        (term.home / 'sample-b.log').touch()
        before = len(term.output)
        term.send('cat sample-')
        wait_pattern(term, rb'ARGS [1-9][0-9]*x6', before)
        before = len(term.output)
        term.send(b'\t')
        term.wait_text('SHELL:log:6', before)

    def test_hidden_preview_and_live_file_refresh_without_help_labels(self):
        term = self.shell(
            """[preview]
enabled = true
show_on = "key_toggle"
show_title = false
show_controls = true
[preview.keys]
close = "f7"
"""
        )
        selected = term.home / 'sample-a.txt'
        selected.write_text('INITIAL_SELECTED')
        (term.home / 'sample-b.txt').write_text('SECOND_SELECTED')
        before = len(term.output)
        term.send('cat sample-')
        term.wait_popup('sample-a.txt', before)
        self.assertNotIn(b'alt-p preview', term.plain(before))
        self.assertNotIn(b'INITIAL_SELECTED', term.plain(before))
        before = len(term.output)
        term.send(b'\x1bp')
        term.wait_text('INITIAL_SELECTED', before)
        self.assertNotIn(b'f7 hide', term.plain(before))
        self.assertNotIn('╭ sample-a.txt '.encode(), term.plain(before))
        before = len(term.output)
        selected.write_text('CHANGED_SELECTED_FILE')
        term.wait_text('CHANGED_SELECTED_FILE', before)
        before = len(term.output)
        term.send(b'\x1b[18~')
        term.wait_for(lambda: b'\x1b[?1006l' in term.output[before:])
        self.assertNotIn(b'alt-p preview', term.plain(before))
        self.assertNotIn(b'CHANGED_SELECTED_FILE', term.plain(before))
        before = len(term.output)
        term.send(b'\t')
        time.sleep(0.12)
        self.assertNotIn(b'SECOND_SELECTED', term.plain(before))

    def test_always_mode_reopens_after_toggle_close_on_next_selection(self):
        term = self.shell('[preview]\nenabled = true\nshow_on = "always"\n')
        (term.home / 'sample-a.txt').write_text('ALWAYS_SELECTED_A')
        (term.home / 'sample-b.txt').write_text('ALWAYS_SELECTED_B')
        before = len(term.output)
        term.send('cat sample-')
        term.wait_text('ALWAYS_SELECTED_A', before)
        before = len(term.output)
        term.send(b'\x1bp')
        time.sleep(0.12)
        self.assertNotIn(b'ALWAYS_SELECTED_A', term.plain(before))
        before = len(term.output)
        term.send(b'\t')
        term.wait_text('ALWAYS_SELECTED_B', before)

    def test_auto_open_waits_for_stable_selection_and_uses_custom_title_icon(self):
        term = self.shell(
            '''[ui]
icons = "unicode"
[icons]
"*.txt" = { glyph = "T", color = "202" }
[preview]
enabled = true
show_on = "on_hover"
on_hover_open_delay = 5000
animation = "reveal"
'''
        )
        (term.home / 'sample-a.txt').write_text('AUTO_PREVIEW_A')
        (term.home / 'sample-b.txt').write_text('AUTO_PREVIEW_B')
        before = len(term.output)
        started = time.monotonic()
        term.send('cat sample-')
        term.wait_popup('sample-a.txt', before)
        time.sleep(0.12)
        # A loaded runner may not schedule this process until the delay has elapsed.
        if time.monotonic() - started < 5:
            self.assertNotIn(b'AUTO_PREVIEW_A', term.plain(before))
        term.wait_text('AUTO_PREVIEW_A', before)
        self.assertIn(b'T sample-a.txt', term.plain(before))

        # Drain the remaining reveal frames before marking the close boundary.
        term.read(0.6)
        before = len(term.output)
        term.send(b'\x1bp')
        time.sleep(0.45)
        self.assertNotIn(b'AUTO_PREVIEW_A', term.plain(before))
        before = len(term.output)
        started = time.monotonic()
        term.send(b'\t')
        time.sleep(0.12)
        if time.monotonic() - started < 5:
            self.assertNotIn(b'AUTO_PREVIEW_B', term.plain(before))
        term.wait_text('AUTO_PREVIEW_B', before)

    def test_sigterm_restores_mouse_and_cancels_the_backend(self):
        term = Fish(wrapped=True, shell=ZSH, after_config='cd "$HOME"\n', lig_config="""[preview]
enabled = true
[preview.text]
backend = "shell"
script = 'touch started; (sleep 1; touch leaked) & wait'
""")
        status = None
        try:
            (term.home / 'sample-a.txt').touch()
            (term.home / 'sample-b.txt').touch()
            term.send('cat sample-')
            term.wait_for(lambda: (term.home / 'started').exists() and b'\x1b[?1006h' in term.output)
            before = len(term.output)
            os.kill(term.pid, signal.SIGTERM)
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                term.read(.02)
                pid, result = os.waitpid(term.pid, os.WNOHANG)
                if pid:
                    status = os.waitstatus_to_exitcode(result)
                    break
            self.assertEqual(status, 128 + signal.SIGTERM)
            self.assertIn(b'\x1b[?1006l', term.output[before:])
            time.sleep(1)
            self.assertFalse((term.home / 'leaked').exists())
        finally:
            if status is None:
                os.kill(term.pid, signal.SIGKILL)
                os.waitpid(term.pid, 0)
            os.close(term.fd)
            term.tmp.cleanup()


@unittest.skipUnless(ZSH and shutil.which('tmux'), 'zsh and tmux are required')
class PreviewScreen(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='lig-preview-', dir='/tmp')
        self.addCleanup(self.cleanup_home, temp)
        self.home = Path(temp.name)
        self.base = ['tmux', '-S', str(self.home / 'socket'), '-f', '/dev/null']
        self.addCleanup(self.close_server)
        config = self.home / 'config/lig'
        config.mkdir(parents=True)
        runtime = self.home / 'runtime'
        runtime.mkdir(mode=0o700)
        (config / 'config.toml').write_text(with_external_providers('[preview]\nenabled = true\n'))
        (self.home / '.zshenv').write_text('skip_global_compinit=1\n')
        (self.home / '.zshrc').write_text(
            "PROMPT=$'FIRST_PROMPT_LINE\npreview-test> '\nRPROMPT='RIGHT_PROMPT'\n"
        )
        (self.home / 'pick-a.txt').write_text('MUST_RESTORE_A\n')
        (self.home / 'pick-b.txt').write_text('MUST_RESTORE_B\n')
        env = dict(os.environ, HOME=str(self.home), ZDOTDIR=str(self.home),
                   XDG_CONFIG_HOME=str(config.parent), XDG_RUNTIME_DIR=str(runtime),
                   XDG_CACHE_HOME=str(self.home / 'cache'),
                   XDG_STATE_HOME=str(self.home / 'state'), XDG_DATA_HOME=str(self.home / 'data'),
                   SHELL=ZSH, LIG_LOG='1')
        for key in ['LIG_TTY', 'LIG_DISABLE', 'LIG_PID', 'INSIDE_EMACS']:
            env.pop(key, None)
        self.env = env
        subprocess.run([BIN, 'install', 'zsh'], env=env, check=True, capture_output=True)

    def close_server(self):
        # Shut down Lig and its child PTY before killing the private tmux server.
        pane = subprocess.run(self.base + ['display-message', '-p', '-t', 'test:0.0', '#{pane_pid}'],
                              capture_output=True, text=True, timeout=5)
        pid = int(pane.stdout) if pane.returncode == 0 and pane.stdout.strip().isdecimal() else 0
        if pid > 0:
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            for _ in range(20):
                if subprocess.run(self.base + ['has-session', '-t', 'test'], capture_output=True, timeout=5).returncode:
                    return
                time.sleep(.03)
        subprocess.run(self.base + ['kill-server'], capture_output=True, timeout=5)

    def cleanup_home(self, temp):
        # Zsh can be writing history as tmux's final hangup arrives.
        for _ in range(20):
            try:
                return temp.cleanup()
            except OSError:
                time.sleep(.05)
        shutil.rmtree(self.home, ignore_errors=True)

    def tmux(self, *args):
        return subprocess.run(self.base + list(args), env=self.env, capture_output=True, text=True,
                              timeout=5, check=True).stdout

    def screen(self):
        return self.tmux('capture-pane', '-pt', 'test:0.0')

    def terminal_position(self):
        return self.tmux('display-message', '-pt', 'test:0.0', '#{cursor_y} #{history_size}').strip()

    def wait(self, check):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            screen = self.screen()
            if check(screen):
                return screen
            time.sleep(.03)
        logs = '\n'.join(log.read_text(errors='replace')[-6000:] for log in self.home.rglob('lig.log'))
        self.fail(f'Condition missing from terminal screen:\n{screen}\n{logs}')

    @staticmethod
    def frame(screen, title='pick-a.txt', contains=None):
        lines = screen.splitlines()
        visible_prefix = title[:max(1, len(title) - 2)] if title is not None else ''
        pattern = re.compile(r'╭[^╮]*╮' if contains else
                             r'╭─+╮' if title is None else r'╭ .*?' + re.escape(visible_prefix) + r'.*? [─]*╮')
        for row, line in enumerate(lines):
            for header in pattern.finditer(line):
                col, right = header.span()
                for bottom in range(row + 1, len(lines)):
                    if lines[bottom][col:col + 1] == '╰' and lines[bottom][right - 1:right] == '╯':
                        if not contains or any(contains in body[col:right] for body in lines[row + 1:bottom]):
                            return row, col, bottom - row + 1, right - col
                        break
        return None

    def start_popup(self, config, cols=100, rows=30, command='cat pick-'):
        (self.home / 'config/lig/config.toml').write_text(with_external_providers(config))
        self.tmux('new-session', '-d', '-x', str(cols), '-y', str(rows), '-s', 'test', '-c', str(self.home),
                  ZSH, '-i')
        self.wait(lambda s: 'RIGHT_PROMPT' in s)
        if command:
            self.tmux('send-keys', '-t', 'test:0.0', '-l', command)

    @unittest.skipUnless(shutil.which('git') and shutil.which('delta'), 'git and delta are required')
    def test_git_delta_expands_to_wide_preview(self):
        def git(*args):
            subprocess.run(['git', *args], cwd=self.home, check=True, capture_output=True)
        git('init', '-q')
        git('config', 'user.name', 'Preview Test')
        git('config', 'user.email', 'preview@example.invalid')
        file = self.home / 'change-git.txt'
        file.write_text('OLD_GIT_MARKER\n')
        git('add', '--', file.name)
        git('commit', '-qm', 'base')
        file.write_text('NEW_GIT_MARKER\n')
        self.start_popup('[preview]\nenabled = true\nadaptive_size = false\nmin_height = 10\n' + generated_git_provider(),
                         cols=180, command='git add change-')
        self.wait(lambda s: self.frame(s, 'change-git.txt') and 'OLD_GIT_MARKER' in s)
        position = self.terminal_position()
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        self.wait(lambda s: (frame := self.frame(s, 'change-git.txt')) and frame[3] >= 80)
        self.tmux('send-keys', '-t', 'test:0.0', 'NPage')
        self.wait(lambda s: 'NEW_GIT_MARKER' in s)
        self.assertEqual(self.terminal_position(), position)

    def test_inline_respects_the_menu_width_floor(self):
        self.start_popup("""[ui]
width = 20
min_width = 42
[preview]
enabled = true
adaptive_size = false
""")
        screen = self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s, None) and self.frame(s))
        menu, pane = self.frame(screen, None), self.frame(screen)
        self.assertEqual(menu[3], 42)
        self.assertEqual(pane[1], menu[1] + menu[3])
        self.tmux('resize-window', '-t', 'test:0', '-x', '61', '-y', '30')
        self.wait(lambda s: self.frame(s, None) and self.frame(s) is None and 'MUST_RESTORE_A' not in s)

    def test_alt_z_does_not_shrink_a_compact_preview(self):
        (self.home / 'pack-a.zip').write_bytes(b'PK\x03\x04')
        self.start_popup("""[preview]
enabled = true
max_height = 2
[preview.archive]
backend = "shell"
script = "printf 'member.txt archive fixture'"
""", command='cat pack-')
        screen = self.wait(lambda s: self.frame(s, 'pack-a.zip') and 'member.txt' in s)
        compact = self.frame(screen, 'pack-a.zip')
        self.assertGreater(compact[2], 2)

        def renders():
            return sum(log.read_text().count('render editing=') for log in self.home.rglob('lig.log'))

        before = renders()
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        after = self.wait(lambda _: renders() > before)
        self.assertEqual(self.frame(after, 'pack-a.zip'), compact)

    def test_alt_z_clamps_inline_height_and_passes_it_to_the_backend(self):
        (self.home / 'pick-a.webm').write_bytes(b'\x1a\x45\xdf\xa3')
        self.start_popup(r"""[preview]
enabled = true
min_height = 4
[preview.media]
backend = "shell"
script = 'printf "CONTENT_HEIGHT_%s\n" "$LIG_PREVIEW_HEIGHT"'
""", rows=14, command='cat pick-a.web')
        self.wait(lambda s: self.frame(s, 'pick-a.webm') and 'CONTENT_HEIGHT_' in s)
        position = self.terminal_position()
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        screen = self.wait(lambda s: (pane := self.frame(s, 'pick-a.webm')) and pane[2] == 12
                           and 'CONTENT_HEIGHT_10' in s)
        self.assertGreater(self.frame(screen, 'pick-a.webm')[1], 0)
        self.assertEqual(self.terminal_position(), position)

    def test_alt_z_keeps_height_when_backend_changes_its_line_count(self):
        (self.home / 'pick-a.webm').write_bytes(b'\x1a\x45\xdf\xa3')
        self.start_popup(r"""[preview]
enabled = true
adaptive_size = false
min_height = 10
max_height = 6
[preview.media]
backend = "shell"
script = "if [ \"$LIG_PREVIEW_HEIGHT\" -ge 8 ]; then printf SINGLE; else printf 'TRIPLE_1\\nTRIPLE_2\\nTRIPLE_3'; fi"
""", command='cat pick-a.web')
        self.wait(lambda s: 'SINGLE' in s and self.frame(s, 'pick-a.webm'))
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        self.wait(lambda s: 'TRIPLE_3' in s and self.frame(s, 'pick-a.webm'))
        for _ in range(5):
            time.sleep(.04)
            screen = self.screen()
            self.assertIn('TRIPLE_3', screen)
            self.assertEqual(self.frame(screen, 'pick-a.webm')[2], 6)

    def test_inline_trades_menu_width_for_long_text_only_as_needed(self):
        (self.home / 'pick-a.txt').write_text('LONG_LINE_' + 'x' * 90 + '\n')
        self.start_popup("""[ui]
width = 70
[preview]
enabled = true
adaptive_size = false
""")
        long = self.wait(lambda s: 'LONG_LINE_' in s and (menu := self.frame(s, None)) and menu[3] == 30)
        long_width = self.frame(long)[3]
        self.assertGreater(long_width, 20)
        self.tmux('send-keys', '-t', 'test:0.0', 'Tab')
        short = self.wait(lambda s: 'MUST_RESTORE_B' in s and (menu := self.frame(s, None)) and menu[3] > 30)
        self.assertLess(self.frame(short, 'pick-b.txt')[3], long_width)

    def test_inline_narrows_the_candidate_list_only_when_visible(self):
        self.start_popup("""[ui]
width = 85
[preview]
enabled = true
show_on = "key_toggle"
""")
        def menu_width(screen):
            match = re.search(r'╭(─+)╮', screen)
            return len(match[1]) + 2 if match else None

        self.wait(lambda s: menu_width(s) == 85)
        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        screen = self.wait(lambda s: self.frame(s) and 'MUST_RESTORE_A' in s)
        frame = self.frame(screen)
        menu = re.search(r'╭(─+)╮', screen.splitlines()[frame[0]])
        self.assertEqual(menu.end(), frame[1], screen)
        self.assertLess(menu_width(screen), 85)
        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        self.wait(lambda s: self.frame(s) is None and menu_width(s) == 85 and 'MUST_RESTORE_A' not in s)

    def test_vertical_menu_moves_to_the_side_with_the_most_room_on_resize(self):
        with (self.home / '.zshrc').open('a') as rc:
            rc.write("if [[ -n $LIG_TTY ]]; then printf 'EARLIER_%02d\\n' {1..16}; fi\n")
        self.start_popup("""[ui]
width = 30
[preview]
enabled = true
adaptive_size = false
""", cols=100, rows=24, command='')
        self.wait(lambda s: 'EARLIER_16' in s and 'RIGHT_PROMPT' in s)
        output_rows = lambda: [
            line for line in self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-').splitlines()
            if line.startswith('EARLIER_')
        ]
        original = output_rows()
        self.assertEqual(len(original), 16)

        def pane_on(screen, width, left):
            menu, preview = self.frame(screen, None), self.frame(screen)
            if menu is None or preview is None or 'MUST_RESTORE_A' not in screen:
                return False
            left_room = menu[1]
            right_room = width - menu[1] - menu[3]
            if menu[3] < 30:
                return False
            if left:
                return left_room > right_room and preview[1] + preview[3] == menu[1]
            return right_room >= left_room and menu[1] + menu[3] == preview[1]

        command = 'cat ' + 'x' * 29 + ' pick-'
        self.tmux('send-keys', '-t', 'test:0.0', '-l', command)
        self.wait(lambda s: pane_on(s, 100, left=True))
        self.assertEqual(output_rows(), original)

        self.tmux('resize-window', '-t', 'test:0', '-x', '90', '-y', '24')
        resized = lambda width: any(
            f'resized to 24x{width}:' in log.read_text(errors='replace')
            for log in self.home.rglob('lig.log')
        )
        self.wait(lambda s: resized(90) and pane_on(s, 90, left=True))
        self.assertEqual(output_rows(), original)
        self.tmux('resize-window', '-t', 'test:0', '-x', '76', '-y', '24')
        self.wait(lambda s: resized(76) and pane_on(s, 76, left=True))
        self.assertEqual(output_rows(), original)
        self.tmux('resize-window', '-t', 'test:0', '-x', '132', '-y', '24')
        self.wait(lambda s: resized(132) and pane_on(s, 132, left=False))
        self.assertEqual(output_rows(), original)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: self.frame(s) is None and command in s and 'RIGHT_PROMPT' in s)
        self.assertEqual(output_rows(), original)

    def test_full_width_zoom_keeps_icons_and_survives_candidate_changes(self):
        (self.home / 'pick-c.png').write_bytes(png())
        self.start_popup("""[ui]
icons = "unicode"
density = "compact"
[icons]
file = { glyph = "◆", color = "196" }
[behavior]
wrap_around = true
[preview]
enabled = true
show_on = "key_toggle"
[preview.image]
backend = "shell"
script = 'touch "$HOME/unrequested-image-preview"; printf "IMAGE_PREVIEW"'
[preview.keys]
zoom = "alt-x"
""")
        self.wait(lambda s: '◆ pick-a.txt' in s and self.frame(s, None))
        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        compact = self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s))
        before = self.terminal_position()

        def horizontal(screen, name, content):
            pane = self.frame(screen, name)
            line = screen.splitlines()[3]
            return (self.frame(screen, None) == (2, 0, 3, 100) and pane == (5, 0, 10, 100)
                    and content in screen and line.startswith('│') and line.endswith('│')
                    and re.search(r'◆ pick-a\.txt +◆ pick-b\.txt +◆ pick-c\.png', line))

        self.tmux('send-keys', '-t', 'test:0.0', 'M-x')
        self.wait(lambda s: horizontal(s, 'pick-a.txt', 'MUST_RESTORE_A'))
        self.assertEqual(self.terminal_position(), before)

        self.tmux('send-keys', '-t', 'test:0.0', 'M-x')
        self.wait(lambda s: self.frame(s) == self.frame(compact))
        self.tmux('send-keys', '-t', 'test:0.0', 'M-x')
        self.wait(lambda s: horizontal(s, 'pick-a.txt', 'MUST_RESTORE_A'))

        self.tmux('send-keys', '-t', 'test:0.0', 'Tab')
        self.wait(lambda s: horizontal(s, 'pick-b.txt', 'MUST_RESTORE_B'))
        self.tmux('send-keys', '-t', 'test:0.0', 'Tab')
        self.wait(lambda s: self.frame(s, None) and self.frame(s, 'pick-b.txt') is None)
        self.assertNotIn('IMAGE_PREVIEW', self.screen())
        self.tmux('send-keys', '-t', 'test:0.0', 'Tab')
        self.wait(lambda s: horizontal(s, 'pick-a.txt', 'MUST_RESTORE_A'))
        self.assertFalse((self.home / 'unrequested-image-preview').exists())

        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        self.wait(lambda s: self.frame(s, None) and 'MUST_RESTORE_A' not in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        self.wait(lambda s: horizontal(s, 'pick-a.txt', 'MUST_RESTORE_A'))
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: self.frame(s) is None and '◆ pick-a.txt' not in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'C-u')
        self.wait(lambda s: 'cat pick-' not in s)
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        self.wait(lambda s: self.frame(s, None))
        self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
        self.wait(lambda s: self.frame(s) == self.frame(compact) and 'MUST_RESTORE_A' in s)

    def test_accepting_a_candidate_ends_the_zoom(self):
        self.start_popup('[preview]\nenabled = true\n')
        self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s))
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        self.wait(lambda s: (pane := self.frame(s)) and pane[3] == 100)
        self.tmux('send-keys', '-t', 'test:0.0', 'Tab')
        self.wait(lambda s: 'MUST_RESTORE_B' in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'Enter')
        self.wait(lambda s: 'preview-test> cat pick-b.txt ' in s and self.frame(s, 'pick-b.txt') is None)
        self.tmux('send-keys', '-t', 'test:0.0', 'C-u')
        self.wait(lambda s: 'cat pick-b.txt' not in s)
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        self.wait(lambda s: (pane := self.frame(s)) and pane[3] < 100 and 'MUST_RESTORE_A' in s)

    def test_menu_goes_above_when_only_the_preview_fits_below(self):
        with (self.home / '.zshrc').open('a') as rc:
            rc.write("if [[ -n $LIG_TTY ]]; then printf 'KEPT_1\\r\\nKEPT_2\\r\\nKEPT_3\\r\\n'; fi\n")
        self.start_popup('[preview]\nenabled = true\n')
        self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s))
        position = self.terminal_position()
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        expanded = self.wait(lambda s: (pane := self.frame(s)) and pane[3] == 100)
        lines = expanded.splitlines()
        prompt = lines.index('FIRST_PROMPT_LINE')
        self.assertEqual(self.frame(expanded, None), (prompt - 3, 0, 3, 100))
        self.assertIn('pick-a.txt', lines[prompt - 2])
        self.assertEqual(self.frame(expanded)[0], prompt + 2)
        self.assertEqual(self.terminal_position(), position)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: 'KEPT_3' in s and self.frame(s) is None)

    def test_text_preview_keeps_its_compact_and_wide_heights_with_max_height(self):
        for i in range(12):
            (self.home / f'pick-extra-{i:02d}.txt').touch()
        for maximum in ('', 'max_height = 6'):
            with self.subTest(maximum=maximum):
                try:
                    self.start_popup(f"""[ui]
height = 12
[preview]
enabled = true
{maximum}
""")
                    screen = self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s, None))
                    self.assertEqual(self.frame(screen, None)[2], 14)
                    self.assertEqual(self.frame(screen)[2], 14)
                    self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
                    self.wait(lambda s: (pane := self.frame(s)) and pane[1:] == (0, 10, 100))
                finally:
                    self.close_server()

    def test_descriptions_disappear_in_both_preview_sizes_and_return_on_close(self):
        specs = self.home / 'config/lig/specs'
        specs.mkdir()
        (specs / 'previewfixture.json').write_text(json.dumps({
            'name': 'previewfixture',
            'args': {'suggestions': [
                {'name': 'pick-a.txt', 'type': 'file', 'description': 'DESCRIPTION_A'},
                {'name': 'pick-b.txt', 'type': 'file', 'description': 'DESCRIPTION_B'},
            ]},
        }))
        for position in ('right', 'bottom'):
            with self.subTest(position=position):
                self.start_popup(f"""[ui]
width = 65
description_position = "{position}"
[preview]
enabled = true
show_on = "key_toggle"
""", command='previewfixture pick-')
                try:
                    self.wait(lambda s: 'DESCRIPTION_A' in s)
                    self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
                    compact = self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s))
                    self.assertNotIn('DESCRIPTION_', compact)
                    self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
                    expanded = self.wait(lambda s: (pane := self.frame(s)) and pane[3] == 100)
                    self.assertNotIn('DESCRIPTION_', expanded)
                    self.tmux('send-keys', '-t', 'test:0.0', 'M-p')
                    self.wait(lambda s: 'DESCRIPTION_A' in s and 'MUST_RESTORE_A' not in s)
                finally:
                    self.close_server()

    def test_inline_scroll_creates_the_missing_rows_and_preserves_history(self):
        self.tmux('new-session', '-d', '-x', '100', '-y', '20', '-s', 'test', '-c', str(self.home),
                  '/bin/sh', '-c', r'printf "\033[1;1HPRE_LIG_OUTPUT\033[19;1H"; exec "$0" -i', ZSH)
        self.wait(lambda s: 'PRE_LIG_OUTPUT' in s and 'RIGHT_PROMPT' in s)
        row, history = map(int, self.terminal_position().split())
        self.assertEqual(row, 19)
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        compact = self.wait(lambda s: 'MUST_RESTORE_A' in s and self.frame(s))
        self.assertIn('FIRST_PROMPT_LINE', compact)
        self.assertEqual(self.frame(compact)[2], 4)
        self.assertEqual(self.terminal_position(), f'{row - 4} {history + 4}')
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        self.wait(lambda s: self.frame(s) == (10, 0, 10, 100) and self.frame(s, None) == (7, 0, 3, 100))
        self.assertEqual(self.terminal_position(), f'{row - 13} {history + 13}')
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        closed = self.wait(lambda s: self.frame(s) is None and 'cat pick-' in s)
        self.assertIn('FIRST_PROMPT_LINE', closed)
        self.assertIn('RIGHT_PROMPT', closed)
        self.assertEqual(self.terminal_position(), f'{row - 13} {history + 13}')
        self.assertEqual(self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-').count('PRE_LIG_OUTPUT'), 1)

    def test_narrow_terminal_keeps_the_vertical_menu(self):
        self.start_popup('[preview]\nenabled = true\n', cols=32, rows=24, command='')
        before = self.terminal_position()
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        screen = self.wait(lambda s: 'pick-a.txt' in s and self.frame(s, None))
        self.assertIsNone(self.frame(screen))
        self.assertNotIn('MUST_RESTORE_A', screen)
        self.assertEqual(self.terminal_position(), before)

    def test_inline_preview_near_bottom_leaves_terminal_in_place(self):
        for i in range(12):
            (self.home / f'pick-extra-{i:02d}').touch()
        with (self.home / '.zshrc').open('a') as rc:
            rc.write("if [[ -n $LIG_TTY ]]; then print -l START_ONE START_TWO START_THREE START_FOUR; fi\n")
        (self.home / 'config/lig/config.toml').write_text(with_external_providers("""[ui]
width = 32
height = 1
[preview]
enabled = true
min_height = 3
"""))
        self.tmux('new-session', '-d', '-x', '100', '-y', '18', '-s', 'test', '-c', str(self.home),
                  '/bin/sh', '-c', r'printf "\033[4;70HPRE_LIG_OUTPUT\033[11;1H"; exec "$0" -i', ZSH)
        original = self.wait(lambda s: 'PRE_LIG_OUTPUT' in s and 'RIGHT_PROMPT' in s)
        position = self.terminal_position()
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        visible = self.wait(lambda s: self.frame(s, None) and 'MUST_RESTORE_A' in s)
        self.assertIn('FIRST_PROMPT_LINE', visible)
        self.assertIn('PRE_LIG_OUTPUT', visible)
        self.assertEqual(self.terminal_position(), position)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: self.frame(s, None) is None and 'cat pick-' in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'C-u')
        self.wait(lambda s: s == original)
        self.assertEqual(self.terminal_position(), position)

    def test_popup_without_visible_preview_scrolls_like_upstream(self):
        for config in ('enabled = false', 'enabled = true\nshow_on = "key_toggle"'):
            with self.subTest(config=config):
                (self.home / 'config/lig/config.toml').write_text(f'[preview]\n{config}\n')
                self.tmux('new-session', '-d', '-x', '100', '-y', '18', '-s', 'test', '-c', str(self.home),
                          '/bin/sh', '-c', r'printf "\033[4;70HPRE_LIG_OUTPUT\033[17;1H"; exec "$0" -i', ZSH)
                try:
                    self.wait(lambda s: 'PRE_LIG_OUTPUT' in s and 'RIGHT_PROMPT' in s)
                    row, history = map(int, self.terminal_position().split())
                    self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
                    visible = self.wait(lambda s: self.frame(s, None) and 'pick-a.txt' in s)
                    self.assertIsNone(self.frame(visible))
                    self.assertIn('FIRST_PROMPT_LINE', visible)
                    self.assertIn('RIGHT_PROMPT', visible)
                    scrollback = self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-')
                    self.assertEqual(scrollback.count('PRE_LIG_OUTPUT'), 1)
                    cursor, scrolled = map(int, self.terminal_position().split())
                    self.assertGreater(scrolled, history)
                    self.assertEqual(row - cursor, scrolled - history)
                    self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
                    self.wait(lambda s: self.frame(s, None) is None and 'cat pick-' in s)
                finally:
                    self.close_server()

    def test_popup_above_first_prompt_after_startup_resize_with_preview_disabled(self):
        (self.home / 'config/lig/config.toml').write_text('[preview]\nenabled = false\n')
        for i in range(12):
            (self.home / f'pick-extra-{i:02d}').touch()
        with (self.home / '.zshrc').open('a') as rc:
            rc.write(r"""
PROMPT='preview-test> '
precmd() {
    [[ ! -e $HOME/startup-ready ]] || return 0
    : > "$HOME/startup-ready"
    until [[ -e $HOME/startup-continue ]]; do sleep .02; done
    printf '\033[31;1H'
    repeat 34 print -r -- STARTUP_BANNER
    printf '\033[31;1H'
}
""")
        self.tmux('new-session', '-d', '-x', '52', '-y', '19', '-s', 'test', '-c', str(self.home),
                  '/bin/sh', '-c', r'printf "\n"; exec "$0" -i', ZSH)
        self.wait(lambda _: (self.home / 'startup-ready').exists())
        self.tmux('resize-window', '-t', 'test:0', '-x', '141', '-y', '31')
        # Let Lig resync with the terminal before Zsh prints the startup banner.
        self.wait(lambda _: any(
            'render editing=false' in line and 'size=(31, 141)' in line
            for log in self.home.rglob('lig.log') for line in log.read_text().splitlines()
        ))
        (self.home / 'startup-continue').touch()
        original = self.wait(lambda s: 'STARTUP_BANNER' in s and 'preview-test>' in s)
        position = self.terminal_position()
        self.assertEqual(int(position.split()[0]), 30)

        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        visible = self.wait(lambda s: self.frame(s, None, contains='pick-a.txt'))
        menu_row, _, menu_height, _ = self.frame(visible, None, contains='pick-a.txt')
        self.assertLessEqual(menu_row + menu_height, 30)
        self.assertEqual(self.terminal_position(), position)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: self.frame(s, None) is None and 'cat pick-' in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'C-u')
        self.wait(lambda s: s == original)
        self.assertEqual(self.terminal_position(), position)

    def test_first_toggle_preserves_output_above_lig_start(self):
        with (self.home / 'config/lig/config.toml').open('a') as config:
            config.write('\n[behavior]\ntoggle_only = true\n\n[keys]\ntoggle = ["ctrl-space"]\n')
        config_path = self.home / 'config/lig/config.toml'
        config_path.write_text(config_path.read_text().replace(
            'cd "$LIG_PREVIEW_FILE" && ls -R',
            'printf ".:\\nPREVIEW_PAYLOAD.txt\\n"'))
        with (self.home / '.zshrc').open('a') as rc:
            rc.write("PROMPT='preview-test> '\n")
        workdir = self.home / 'work'
        directory = workdir / 'pick-folder'
        directory.mkdir(parents=True)
        (directory / 'PREVIEW_PAYLOAD.txt').touch()
        self.tmux('new-session', '-d', '-x', '140', '-y', '30', '-s', 'test', '-c', str(workdir),
                  '/bin/sh', '-c', r'printf "\033[1;1HPRE_LIG_OUTPUT\033[20;1H"; exec "$0" -i', ZSH)
        original = self.wait(lambda s: 'PRE_LIG_OUTPUT' in s and 'RIGHT_PROMPT' in s)
        self.assertIn('preview-test>', original.splitlines()[19])
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cd ')
        self.wait(lambda s: 'preview-test> cd ' in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'C-Space')
        self.wait(lambda s: 'pick-folder/' in s)
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'pick-')
        visible = self.wait(lambda s: 'PREVIEW_PAYLOAD.txt' in s and 'pick-folder/' in s)
        self.assertRegex(visible, r'preview-test> cd pick- +RIGHT_PROMPT')
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        restored = self.wait(lambda s: 'PREVIEW_PAYLOAD' not in s and 'pick-folder/' not in s)
        self.assertIn('PRE_LIG_OUTPUT', restored)
        scrollback = self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-')
        self.assertEqual(scrollback.count('PRE_LIG_OUTPUT'), 1)

    def test_upward_inline_preview_restores_overwritten_output_after_resize(self):
        with (self.home / '.zshrc').open('a') as rc:
            rc.write("if [[ -n $LIG_TTY ]]; then printf 'PRIOR_%02d\\n' {1..310}; fi\n")
        self.tmux('new-session', '-d', '-x', '100', '-y', '24', '-s', 'test', '-c', str(self.home),
                  ZSH, '-i')
        self.wait(lambda s: 'RIGHT_PROMPT' in s and 'PRIOR_310' in s)
        baseline = self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-')
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        visible = self.wait(lambda s: 'MUST_RESTORE_A' in s)
        row = lambda screen, text: next(i for i, line in enumerate(screen.splitlines()) if text in line)
        self.assertLess(row(visible, 'MUST_RESTORE_A'), row(visible, 'FIRST_PROMPT_LINE'), visible)
        self.assertIn('RIGHT_PROMPT', visible)
        row_before, history_before = map(int, self.terminal_position().split())
        self.tmux('send-keys', '-t', 'test:0.0', 'M-z')
        expanded = self.wait(lambda s: (pane := self.frame(s)) and pane[1:] == (0, 10, 100))
        prompt = row(expanded, 'FIRST_PROMPT_LINE')
        self.assertEqual(self.frame(expanded, None), (prompt + 2, 0, 3, 100))
        self.assertIn('pick-a.txt', expanded.splitlines()[prompt + 3])
        self.assertEqual(self.frame(expanded)[0] + 10, prompt)
        self.assertEqual(self.terminal_position(), f'{row_before - 3} {history_before + 3}')
        self.tmux('resize-window', '-t', 'test:0', '-x', '120', '-y', '24')
        resized = self.wait(lambda s: (pane := self.frame(s)) and pane[3] == 120 and 'MUST_RESTORE_A' in s)
        self.assertIn('RIGHT_PROMPT', resized)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        self.wait(lambda s: 'MUST_RESTORE' not in s and 'pick-a.txt' not in s)
        restored = self.tmux('capture-pane', '-pt', 'test:0.0', '-S', '-')
        self.assertEqual([l for l in baseline.splitlines() if l.startswith('PRIOR_')],
                         [l for l in restored.splitlines() if l.startswith('PRIOR_')])

    def test_wrapped_command_rows_survive_the_overlay(self):
        self.tmux('new-session', '-d', '-x', '80', '-y', '24', '-s', 'test', '-c', str(self.home),
                  ZSH, '-i')
        self.wait(lambda s: 'preview-test>' in s)
        command = 'cat operand_' + 'x' * 100 + ' pick-'
        self.tmux('send-keys', '-t', 'test:0.0', '-l', command)
        visible = self.wait(lambda s: 'MUST_RESTORE_A' in s)
        def input_rows(screen):
            rows = screen.splitlines()
            start = next(i for i, row in enumerate(rows) if row.startswith('preview-test> cat operand_'))
            return rows[start:start + 2]

        prompt = input_rows(visible)
        self.assertEqual(''.join(prompt), 'preview-test> ' + command)
        self.tmux('send-keys', '-t', 'test:0.0', 'Escape')
        restored = self.wait(lambda s: 'MUST_RESTORE' not in s and 'pick-a.txt' not in s)
        self.assertEqual(input_rows(restored), prompt)

    def test_resize_retains_independent_scroll(self):
        config = self.home / 'config/lig/config.toml'
        config.write_text(config.read_text().replace('enabled = true\n',
                                                     'enabled = true\nadaptive_size = false\nmin_height = 8\n', 1))
        (self.home / 'pick-a.txt').write_text('\n'.join(MARKS))
        self.tmux('new-session', '-d', '-x', '100', '-y', '26', '-s', 'test', '-c', str(self.home),
                  ZSH, '-i')
        self.wait(lambda s: 'preview-test>' in s)
        self.tmux('send-keys', '-t', 'test:0.0', '-l', 'cat pick-')
        self.wait(lambda s: 'ROW_01' in s)
        self.tmux('send-keys', '-t', 'test:0.0', 'PageDown')

        def first_row(screen):
            return next(iter(re.findall(r'ROW_\d+', screen)), None)

        scrolled = self.wait(lambda s: first_row(s) not in (None, 'ROW_01'))
        self.tmux('resize-window', '-t', 'test:0', '-x', '120', '-y', '28')
        self.wait(lambda s: first_row(s) == first_row(scrolled) and 'RIGHT_PROMPT' in s)



if __name__ == '__main__':
    unittest.main(verbosity=2)
