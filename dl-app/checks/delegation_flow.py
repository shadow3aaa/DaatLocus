"""Check the HTTP child_result payload against actual committed request routes."""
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


class TreeModel(Model):
    def answer(self, payload, _prompt):
        task = payload['request']['text']
        children = payload['child_result'] or []
        # Record exactly what crossed the HTTP boundary, not a reconstruction.
        self.server.calls[task].append(children)
        if task == 'tree' and not children:
            return dict(kind='parallel', text=[f'branch-{i}' for i in range(9)])
        if task == 'tree' and len(children) == 9:
            return dict(kind='delegate', text='after-join')
        if task == 'branch-0' and not children:
            return dict(kind='delegate', text='grand-A')
        if task == 'branch-1' and not children:
            return dict(kind='parallel', text=['grand-B','grand-C'])
        if task == 'branch-2' and len(self.server.calls[task]) == 1:
            return dict(kind='parallel', text=[])
        return dict(kind='finish', text=f'done:{task}')


def verify(db, calls):
    events = [json.loads(body) for body, in db.execute('SELECT body FROM facts ORDER BY id')]
    root, = [e['Accept'][3] for e in events if 'Accept' in e]
    root_actor = root['core']
    tasks = {(): ('tree',root_actor)}
    published = set()
    for e in events:
        if 'Delegate' in e:
            parent, child, worker, body, turn = e['Delegate']
            p, c = tuple(parent['children']), tuple(child['children'])
            assert parent == dict(root,children=list(p)) and child == dict(root,children=list(c))
            assert c[:-1] == p and c not in tasks and turn['actor'] == tasks[p][1]
            tasks[c] = (body['text'],worker)
        elif 'Publish' in e and 'Result' in e['Publish'][2]:
            req, dest, notice, turn = e['Publish']; c = tuple(req['children'])
            assert req == dict(root,children=list(c)) and c not in published
            assert turn['actor'] == tasks[c][1]
            assert dest == ({'Actor':tasks[c[:-1]][1]} if c else {'Owner':root_actor})
            assert notice['Result']['Success']['text'] == f'done:{tasks[c][0]}'
            published.add(c)
    expected = {(): 'tree', **{(i,): f'branch-{i}' for i in range(9)}, (9,): 'after-join',
                (0,0): 'grand-A', (1,0): 'grand-B', (1,1): 'grand-C'}
    assert {c:value[0] for c,value in tasks.items()} == expected
    assert published == set(expected)
    for p, task in expected.items():
        batches = [[]]
        direct = sorted(c for c in expected if c and c[:-1] == p)
        if not p: batches.append(direct[:9])
        if direct: batches.append(direct)
        if task == 'branch-2': batches.append([])  # empty fan-out yields without a child wait
        want = [[(dict(root,children=list(c)), f'done:{expected[c]}') for c in group] for group in batches]
        got = [[(req,phase['Finished']['Success']['text']) for req,phase in delivery] for delivery in calls[task]]
        assert got == want,(task,got,want)


def run():
    with tempfile.TemporaryDirectory() as data, ThreadingHTTPServer(('127.0.0.1',0),TreeModel) as http:
        http.calls = defaultdict(list)
        threading.Thread(target=http.serve_forever, daemon=True).start()
        configure(data, f'http://127.0.0.1:{http.server_port}', 'tree-fixture')
        env = dict(os.environ, DL_DATA_DIR=data, TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='1000', TESSERA_HEADLESS_HEIGHT='900')
        w = Window(env)
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            w.click('给 Core 的消息'); w.call('text',text='tree'); w.click('发送任务')
            deadline = time.monotonic() + 45
            while 'done:tree' not in w.labels():
                assert time.monotonic() < deadline, dict(http.calls)
        finally:
            w.close(); http.shutdown()
        with closing(sqlite3.connect(Path(data)/'dl.sqlite')) as db:
            verify(db, http.calls)
        print('HTTP joins: root 9 then 10 direct results; nested parents 1 and 2; empty batch resumed')
        print('SQLite: all 14 request IDs, return destinations and terminal payloads verified')


if __name__ == '__main__': run()
