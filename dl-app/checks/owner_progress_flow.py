"""Compare native card contents to committed (destination, request) progress before/after reopen."""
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


class ProgressModel(Model):
    def answer(self, payload, prompt):
        task = payload['request']['text']
        if task == 'research' and payload['child_result'] is None:
            assert self.server.release.wait(40), 'first task was not released'
            return dict(kind='delegate', text='lookup')
        return dict(kind='finish', text=f'finished:{task}')


def walk(node):
    yield node
    for child in node['children']:
        yield from walk(child)


def card_progress(w):
    w.call('render', frames=3)
    root = w.call('snapshot')['snapshot']['root']
    result = {}
    # MD3 card content renders as a column of sibling text nodes. Inspect that
    # group rather than a screen-wide set (which loses duplicates and routing).
    for column in walk(root):
        if column['fn_name'] != 'column':
            continue
        labels = [(n.get('accessibility') or {}).get('label') for n in column['children'] if n['bounds']]
        for task in ('research', 'direct', 'lookup'):
            if task in labels:
                assert task not in result
                result[task] = [s.removeprefix('进展 · ') for s in labels if s and s.startswith('进展 · ')]
    return result


def journal(data):
    with closing(sqlite3.connect(Path(data)/'dl.sqlite')) as db:
        events = [json.loads(row[0]) for row in db.execute('SELECT body FROM facts ORDER BY id')]
    requests = {}
    for e in events:
        if 'Accept' in e:
            _, _, body, r = e['Accept']; requests[body['text']] = r
        if 'Delegate' in e:
            _, r, _, body, _ = e['Delegate']; requests[body['text']] = r
    a, b = requests['research'], requests['direct']
    assert a != b and a['core'] == b['core'] and not (a['children'] or b['children'])
    progress = [(r, dest, notice['Progress']) for e in events if 'Publish' in e
                for r, dest, notice, _ in [e['Publish']] if 'Progress' in notice]
    assert any(r == requests['lookup'] and 'Actor' in dest for r, dest, _ in progress)
    return {task:[msg for r, dest, msg in progress if r == req and dest == {'Owner':a['core']}]
            for task, req in requests.items()}


def run():
    with tempfile.TemporaryDirectory() as data, ThreadingHTTPServer(('127.0.0.1', 0), ProgressModel) as http:
        http.release = threading.Event()
        threading.Thread(target=http.serve_forever, daemon=True).start()
        configure(data, f'http://127.0.0.1:{http.server_port}', 'progress-fixture')
        env = dict(os.environ, DL_DATA_DIR=data, TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='1000', TESSERA_HEADLESS_HEIGHT='1500')
        w = Window(env)
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            for task in ('research', 'direct'):
                w.click('给 Core 的消息'); w.call('text', text=task); w.click('发送任务')
            live = card_progress(w)
            assert len(live['research']) == 1 and live['direct'] == [], live
            http.release.set()
            deadline = time.monotonic() + 40
            while not {'finished:research','finished:direct'}.issubset(w.labels()):
                assert time.monotonic() < deadline
            finished = card_progress(w)
        finally:
            http.release.set(); w.close(); http.shutdown()
        expected = journal(data)
        assert [len(expected[t]) for t in ('research','direct','lookup')] == [2,1,0], expected
        assert finished == expected, (finished, expected)
        w = Window(env)
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            restored = card_progress(w)
            assert restored == expected, (restored, expected)
        finally: w.close()
        print('While first Core turn held: first card 1, queued card 0')
        print('SQLite Owner progress == native cards == cold reopen:', expected)


if __name__ == '__main__': run()
