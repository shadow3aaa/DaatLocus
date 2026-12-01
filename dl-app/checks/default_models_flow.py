"""Exercise default-model settings and automatic titles with a local model."""
import json
import os
import sys
import tempfile
import threading
import time
import tomllib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import native_flow
from providers_flow import accessible_node, settle, wait_for
from settings_flow import click_switch, open_settings


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.received.append(request)
        payload = json.dumps({'choices': [{'message': {'content': 'Fixture title\nDiscard this line'}}]}).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def assert_menu_check(window, selected, other):
    def descendants(node):
        for child in node['children']:
            yield child
            yield from descendants(child)

    def icons(node):
        return [child['bounds'] for child in descendants(node) if child['fn_name'] == 'icon']

    checked = accessible_node(window, selected, 'MenuItemRadio')
    unchecked = accessible_node(window, other, 'MenuItemRadio')
    mark, = icons(checked)
    assert icons(unchecked) == []
    bounds = checked['bounds']
    assert mark['width'] == mark['height'] == 16, mark
    assert bounds['x'] + bounds['width'] - (mark['x'] + mark['width']) <= 20, (bounds, mark)


def check(width):
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        server.received = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        path = Path(directory, 'config.toml')
        path.write_text(f'''locale = "zh-CN"
main_model = "a"
[providers.fixture]
type = "openai-compatible"
base_url = "http://127.0.0.1:{server.server_port}/v1"
api_key = "fixture"
[models.a]
provider = "fixture"
model_id = "initial-model"
[models.b]
provider = "fixture"
model_id = "chat-fixture"
[models.c]
provider = "fixture"
model_id = "gpt-5.4"
[models.c.details]
name = "fast-fixture"
''', encoding='utf8')
        compact = width < 840
        env = dict(os.environ, DL_IN_MEMORY='0', DL_DATA_DIR=directory,
                   TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH=str(width),
                   TESSERA_HEADLESS_HEIGHT='790', TESSERA_HEADLESS_SCALE_FACTOR='1')
        window = native_flow.Window(env)
        try:
            open_settings(window, compact)
            window.click('默认模型')
            labels = settle(window)
            assert {'模型', '提示词', '聊天模型', '快速模型', '思考预算', '自动生成对话标题'} <= labels.keys()
            assert '启用聊天建议' not in labels
            window.click('提示词')
            labels = settle(window)
            assert {'模型', '提示词'} <= labels.keys() and '聊天模型' not in labels
            window.click('模型')
            for control, value, current in [('选择聊天模型', 'chat-fixture', 'initial-model'),
                                            ('选择快速模型', 'fast-fixture', '使用聊天模型')]:
                window.click(control)
                labels = settle(window)
                assert_menu_check(window, current, value)
                window.click(value)
                settle(window)
            window.click('思考预算')
            labels = settle(window)
            assert {'调整思考深度', '关闭'} <= labels.keys(), labels
            assert not {'none', 'low', 'mid', 'high', 'xhigh', 'max', '低', '中', '高', '超高', '最高'} & labels.keys(), labels
            if capture := os.environ.get('DL_BUDGET_SHEET_CAPTURE'):
                window.call('render', frames=1, out=capture)
            root = window.call('snapshot')['snapshot']['root']
            def sliders(node):
                access = node.get('accessibility') or {}
                if access.get('role') == 'Slider':
                    yield node
                for child in node['children']:
                    yield from sliders(child)
            control, = sliders(root)
            assert control['accessibility']['label'] == '调整思考深度'
            assert control['accessibility']['value'] == '关闭'
            bounds = control['bounds']
            window.click_bounds({**bounds, 'x': bounds['x'] + bounds['width'] * .4, 'width': 1})
            labels = settle(window)
            assert tomllib.loads(path.read_text(encoding='utf8'))['fast_reasoning'] == 'mid'
            updated = sliders(window.call('snapshot')['snapshot']['root'])
            control, = updated
            assert '中' in labels and control['accessibility']['value'] == '中'
            if capture := os.environ.get('DL_BUDGET_SHEET_CAPTURE_MID'):
                window.call('render', frames=1, out=capture)
            bounds = control['bounds']
            window.click_bounds({**bounds, 'x': bounds['x'] + bounds['width'] * .99, 'width': 1})
            settle(window)
            assert tomllib.loads(path.read_text(encoding='utf8'))['fast_reasoning'] == 'max'
            control, = sliders(window.call('snapshot')['snapshot']['root'])
            bounds = control['bounds']
            window.click_bounds({**bounds, 'x': bounds['x'] + bounds['width'] * .4, 'width': 1})
            settle(window)
            assert tomllib.loads(path.read_text(encoding='utf8'))['fast_reasoning'] == 'mid'
            window.click_bounds({'x': 8, 'y': 40, 'width': 1, 'height': 1})
            settle(window)
            assert tomllib.loads(path.read_text(encoding='utf8'))['auto_title'] is True
            click_switch(window, '自动生成对话标题')
            assert tomllib.loads(path.read_text(encoding='utf8'))['auto_title'] is False
            click_switch(window, '自动生成对话标题')
            saved = tomllib.loads(path.read_text(encoding='utf8'))
            assert (saved['main_model'], saved['fast_model'], saved['fast_reasoning'], saved['auto_title']) == ('b', 'c', 'mid', True), saved
            window.click('返回')
            window.click('返回')
            assert 'chat-fixture' in settle(window)
            window.click('新建会话')
            window.click('给 Core 的消息')
            window.call('text', text='Example first message')
            window.click('发送任务')
            deadline = time.monotonic() + 10
            while not server.received and time.monotonic() < deadline:
                settle(window)
            assert len(server.received) == 1
            request = server.received[0]
            assert request['model'] == 'gpt-5.4' and request['reasoning_effort'] == 'medium'
            assert request['messages'][1] == {'role': 'user', 'content': 'Example first message'}
            if compact:
                window.click('打开侧栏')
            wait_for(window, 'Fixture title')
        finally:
            window.close()
            server.shutdown()
    print(f'Default models at {width}px: tabs, saved selections, budget and automatic title passed')


if __name__ == '__main__':
    if len(sys.argv) == 2:
        native_flow.BIN = Path(sys.argv[1]).resolve()
    for width in (480, 1100):
        check(width)
