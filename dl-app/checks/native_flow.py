"""Exercise native input, a real HTTP adapter, SQLite commits and reopening.

Build with `cargo build --locked --features tessera-ui/headless` first. The
script uses a private temporary profile and a scripted loopback model endpoint.
"""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import threading
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT.parent / 'target/debug' / ('dl_app.exe' if os.name == 'nt' else 'dl_app')

def configure(data, url, model):
    Path(data, 'config.toml').write_text(f'''locale = "zh-CN"\nmain_model = "default"\nauto_title = false\n\n[providers.fixture]\ntype = "openai-compatible"\nbase_url = "{url}/v1"\napi_key = "fixture"\n\n[models.default]\nprovider = "fixture"\nmodel_id = "{model}"\n''', encoding='utf8')


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_): pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        payload = json.loads(data['messages'][-1]['content'])
        response = self.answer(payload, data['messages'][0]['content'])
        body = json.dumps({'choices': [{'message': {'content': json.dumps(response)}}]}).encode()
        self.send_response(200); self.send_header('Content-Length', str(len(body)))
        self.end_headers(); self.wfile.write(body)

    def answer(self, payload, prompt):
        if 'worker' in prompt.split(' of ')[0]:
            return dict(kind='note', text='native integration note')
        if payload['child_result'] is not None:
            return dict(kind='finish', text='Integration complete')
        return dict(kind='delegate', text='Save the requested note')


class Window:
    def __init__(self, env):
        self.p = subprocess.Popen([str(BIN)], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  encoding='utf8', errors='replace')
        assert self.read().get('event') == 'ready'

    def read(self):
        while True:
            line = self.p.stdout.readline()
            if not line: raise RuntimeError(f'native renderer exited: {self.p.poll()}')
            if line.startswith('{'): return json.loads(line)

    def call(self, cmd, **fields):
        self.p.stdin.write(json.dumps({'cmd':cmd, **fields})+'\n'); self.p.stdin.flush()
        result = self.read(); assert result['ok'],result
        return result

    def labels(self):
        self.call('render',frames=3)
        result={}
        def walk(node):
            a=node.get('accessibility') or {}; label=a.get('label') or a.get('value')
            if label and node['bounds']: result[label]=node['bounds']
            for c in node['children']: walk(c)
        walk(self.call('snapshot')['snapshot']['root']); return result

    def click(self, label):
        labels=self.labels(); assert label in labels,(label,list(labels)); b=labels[label]
        self.click_bounds(b)

    def click_bounds(self, b):
        x=b['x']+b['width']/2; y=b['y']+b['height']/2
        for kind in ('move','press','release'):
            self.call('input',kind=kind,x=x,y=y,button='left');self.call('render',frames=2)

    def close(self):
        self.call('shutdown'); self.p.wait(timeout=15)


def run():
    with tempfile.TemporaryDirectory() as data, ThreadingHTTPServer(('127.0.0.1',0),Model) as http:
        threading.Thread(target=http.serve_forever,daemon=True).start()
        configure(data, f'http://127.0.0.1:{http.server_port}', 'native-fixture')
        env=dict(os.environ, DL_DATA_DIR=data,TESSERA_HEADLESS='1',TESSERA_HEADLESS_WIDTH='1000',TESSERA_HEADLESS_HEIGHT='900')
        w=Window(env)
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            w.click('笔记设备：未授权 · 允许写入');w.click('给 Core 的消息');w.call('text',text='save a note');w.click('发送任务')
            for _ in range(120):
                labels=w.labels()
                if 'Integration complete' in labels: break
            else: raise AssertionError(list(labels))
            w.click('查看 Worker 详情'); assert '返回会话' in w.labels();w.click('返回会话')
            print('native input → core → worker → note receipt → core result → detail/back: OK')
        finally: w.close()
        w=Window(env)
        try:
            if '打开工作区' in w.labels(): w.click('打开工作区')
            assert 'Integration complete' in w.labels()
        finally: w.close()
        with closing(sqlite3.connect(Path(data)/'dl.sqlite')) as db:
            assert db.execute('select count(*) from notes').fetchone()==(1,)
        print('cold reopen: result restored; device note count = 1')
        http.shutdown()

if __name__=='__main__':run()
