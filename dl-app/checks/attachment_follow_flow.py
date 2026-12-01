"""Two jobs on the same Worker. Check model input, on-demand preview and the committed ref."""
from collections import defaultdict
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


class InboxModel(Model):
    def answer(self, payload, prompt):
        task = payload['request']['text']
        calls = self.server.inboxes[task]
        calls.append(payload)
        if task.startswith('delegate:') and payload['child_result'] is None:
            return dict(kind='delegate', text=task.split(':')[1])
        if task == 'older' and len(calls) == 1:
            # Keep this Worker turn occupied while the owner admits the second job
            # and follows the first one. Yield so both inboxes cross HTTP anew.
            assert self.server.release.wait(40), 'native input did not complete'
            return dict(kind='parallel', text=[])
        return dict(kind='finish', text=f'finished:{task}')


def click_card_action(w, task, action):
    # Choose the nearest matching action below the requested card text.
    labels = w.labels()
    top = labels[task]['y']
    def buttons(node):
        a, b = node.get('accessibility') or {}, node.get('bounds')
        if b and a.get('label') == action and top < b['y']:
            yield b
        for child in node['children']:
            yield from buttons(child)
    bounds = list(buttons(w.call('snapshot')['snapshot']['root']))
    assert bounds, (task, action)
    w.click_bounds(min(bounds, key=lambda b: b['y']))


def run():
    with tempfile.TemporaryDirectory() as data, ThreadingHTTPServer(('127.0.0.1', 0), InboxModel) as http:
        http.inboxes, http.release = defaultdict(list), threading.Event()
        threading.Thread(target=http.serve_forever, daemon=True).start()
        configure(data, f'http://127.0.0.1:{http.server_port}', 'inbox-fixture')
        env = dict(os.environ, DL_DATA_DIR=data, TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='1000', TESSERA_HEADLESS_HEIGHT='1700')
        w = Window(env)
        content = 'Attachment addressed to older only'
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            for task in ('older', 'newer'):
                w.click('给 Core 的消息'); w.call('text', text='delegate:'+task); w.click('发送任务')
                deadline = time.monotonic() + 20
                while task not in w.labels(): assert time.monotonic() < deadline, task
            w.click('附件与约束'); w.click('文本附件或约束'); w.call('text', text=content); w.click('添加文本附件')
            click_card_action(w, 'older', '将草稿作为任务补充')
            click_card_action(w, 'older', '查看 Worker 详情')
            before = w.labels()
            preview, = [label for label in before if label.startswith('查看文本附件 #')]
            assert '任务补充 1' in before and content not in before
            w.click(preview); assert content in w.labels()
            w.click('返回会话'); click_card_action(w, 'newer', '查看 Worker 详情')
            other_labels = w.labels()
            assert 'newer' in other_labels and preview not in other_labels and content not in other_labels
            w.click('返回会话')
            http.release.set()
            deadline = time.monotonic() + 40
            while not {'finished:older','finished:newer'}.issubset(w.labels()):
                assert time.monotonic() < deadline, dict(http.inboxes)
        finally:
            http.release.set(); w.close(); http.shutdown()

        with closing(sqlite3.connect(Path(data)/'dl.sqlite')) as db:
            ref, = db.execute('SELECT id FROM attachments WHERE content=?', (content,)).fetchone()
            facts = [json.loads(raw) for raw, in db.execute('SELECT body FROM facts ORDER BY id')]
        jobs = {body['text']: (req,actor) for e in facts if 'Delegate' in e for _,req,actor,body,_ in [e['Delegate']]}
        (target,worker),(other,other_worker) = jobs['older'],jobs['newer']
        assert target != other and target['core'] == other['core'] and worker == other_worker
        assert preview == f'查看文本附件 #{ref}'
        expected = {'text':'', 'attachments':[ref], 'constraints':[]}
        follows = [e['Follow'] for e in facts if 'Follow' in e]
        assert follows == [[target, worker, expected]], follows
        resolved = dict(expected, attachment_text=[content])
        assert [p['followups'] for p in http.inboxes['older']] == [[], [resolved]]
        newer, = http.inboxes['newer']
        assert newer['followups'] == [] and content not in json.dumps(newer)
        assert newer['request']['attachments'] == [] and newer['attachment_text'] == []
        print(f'SQLite: one Follow to {target}, Worker {worker}, refs=[{ref}]')
        print(f'HTTP: older={resolved}; newer has no attachment reference or text')
        print('Native detail: older expanded original text; newer exposed neither preview nor text')


if __name__ == '__main__': run()
