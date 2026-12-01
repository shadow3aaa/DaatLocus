"""Launch the real app with an unusable disk workspace, change state and reopen."""
import os
from pathlib import Path
from tempfile import TemporaryDirectory

from native_flow import Window


def run():
    with TemporaryDirectory() as tmp:
        # A file instead of a directory: any attempt to open the disk backend fails.
        marker = Path(tmp, 'existing-profile')
        marker.write_bytes(b'untouched')
        env = dict(os.environ, DL_IN_MEMORY='1', DL_DATA_DIR=str(marker), TESSERA_HEADLESS='1')
        cwd = Path.cwd()
        os.chdir(tmp)  # catch accidental config.toml writes relative to the process
        try:
            for first in (True, False):
                w = Window(env)
                try:
                    if '打开工作区' in w.labels(): w.click('打开工作区')
                    labels = w.labels()
                    assert '会话 1' in labels and '会话 2' not in labels
                    if first:
                        w.click('新建会话'); assert '会话 2' in w.labels()
                        w.click('设置'); w.click('界面语言 · zh-CN')
                        assert 'Interface language · en-US' in w.labels()
                finally:
                    w.close()
            assert set(Path(tmp).iterdir()) == {marker} and marker.read_bytes() == b'untouched'
            print('Memory launch: config and sessions reset on reopen; profile unchanged, no workspace files created')
        finally:
            os.chdir(cwd)


if __name__ == '__main__': run()
