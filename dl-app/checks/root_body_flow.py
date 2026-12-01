"""Compare cold-start native root-card previews with the bodies accepted by SQLite."""
from contextlib import closing
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import sqlite3
import tempfile
import threading
import time

from native_flow import Model, Window, configure


class ReceiptModel(Model):
    def answer(self, payload, prompt):
        return dict(kind='finish', text='Received')


def open_workspace(env):
    w = Window(env)
    if '打开工作区' in w.labels(): w.click('打开工作区')
    return w


def run():
    samples = [(['Source A'], ['Constraint A']),
               (['Source B', 'Appendix B'], ['Constraint B', 'Keep B private'])]
    with tempfile.TemporaryDirectory() as data, ThreadingHTTPServer(('127.0.0.1', 0), ReceiptModel) as http:
        threading.Thread(target=http.serve_forever, daemon=True).start()
        configure(data, f'http://127.0.0.1:{http.server_port}', 'preview-fixture')
        env = dict(os.environ, DL_DATA_DIR=data, TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='1000', TESSERA_HEADLESS_HEIGHT='1600')
        w = open_workspace(env)
        try:
            w.click('附件与约束')
            for n, (texts, constraints) in enumerate(samples, 1):
                for button, entries in [('添加文本附件', texts), ('添加约束', constraints)]:
                    for value in entries:
                        w.click('文本附件或约束'); w.call('text', text=value); w.click(button)
                w.click('发送任务')
                deadline = time.monotonic() + 30
                while True:
                    labels = w.labels()
                    if len([s for s in labels if s.startswith('查看原始输入 · 任务 #')]) == n and '移除附件与约束' not in labels:
                        break
                    assert time.monotonic() < deadline, list(labels)
        finally:
            w.close(); http.shutdown()

        with closing(sqlite3.connect(Path(data)/'dl.sqlite')) as db:
            accepts = [json.loads(raw)['Accept'] for raw, in db.execute(
                "SELECT body FROM facts WHERE json_type(body,'$.Accept') IS NOT NULL ORDER BY id")]
            catalogue = dict(db.execute('SELECT id,content FROM attachments'))
        assert len(accepts) == 2 and accepts[0][0] == accepts[1][0] and accepts[0][1] != accepts[1][1]
        all_constraints = {c for _, _, b, _ in accepts for c in b['constraints']}
        w = open_workspace(env)
        try:
            for (core, key, body, r), (texts, constraints) in zip(accepts, samples):
                refs = body['attachments']
                assert r == dict(core=core, key=key, children=[])
                assert body['text'] == '' and [catalogue[i] for i in refs] == texts and body['constraints'] == constraints
                w.click(f'查看原始输入 · 任务 #{key}')
                labels = w.labels()
                assert all_constraints.intersection(labels) == set(body['constraints'])
                assert {s for s in labels if s.startswith('查看文本附件 #')} == {f'查看文本附件 #{i}' for i in refs}
                assert not set(catalogue.values()).intersection(labels)
                for ref in refs:
                    w.click(f'查看文本附件 #{ref}')
                    assert set(catalogue.values()).intersection(w.labels()) == {catalogue[ref]}
                    w.click(f'收起文本附件 #{ref}')
                w.click(f'收起原始输入 · 任务 #{key}')
                assert not all_constraints.intersection(w.labels())
                print(f'Cold card core={core} key={key}: refs={refs}, texts={texts}, constraints={constraints}; matched Accept.body')
        finally: w.close()


if __name__ == '__main__': run()
