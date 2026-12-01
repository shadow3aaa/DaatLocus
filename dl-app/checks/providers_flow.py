"""Exercise provider management through the actual adaptive settings UI."""
import json
import os
import sys
import tempfile
import threading
import time
import tomllib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs

import native_flow
from settings_flow import open_settings


class DeviceLogin(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != '/v1/models':
            self.send_error(404)
            return
        self.server.catalog_calls += 1
        data = json.dumps(dict(data=[
            dict(id='fixture-model'),
            dict(id='deepseek-fixture', name='DeepSeek Vision',
                 modalities=dict(input=['text', 'image/png'], output=['text']),
                 capabilities=dict(tools=dict(supported=True), reasoning=dict(supported=True))),
            dict(id='gemini-fixture', name='Gemini Fixture'),
            dict(id='vision-fixture'),
            dict(id='deepseek-fixture'),
        ])).encode()
        fixture = self.server.catalog_fixture
        if fixture == 'unauthorized':
            data = b'{"error":{"message":"fixture-private-response"}}'
        elif fixture == 'invalid-json':
            data = b'<html>fixture-private-response</html>'
        elif fixture == 'reference-openai':
            data = json.dumps(dict(data=[dict(id=model_id) for model_id in (
                'gpt-5.6-sol', 'gpt-6-astra', 'gpt-6.1-sol', 'gpt-6.2-astra', 'gpt-6.2-sol',
            )])).encode()
        elif fixture == 'reference-prefixed':
            data = json.dumps(dict(data=[dict(id=model_id) for model_id in (
                'boundless/gpt-5.6-sol', 'dothoosh/gpt-6.2-astra', 'openai/gpt-6-astra',
                'private-fixture/gpt-6-astra',
            )])).encode()
        elif fixture == 'reference':
            data = json.dumps(dict(data=[
                dict(id='gpt-6.2-sol'),
                dict(id='gpt-6.2-astra', input_modalities=['audio'], output_modalities=[],
                     capabilities=dict(tools=False), supported_reasoning_levels=[]),
                dict(id='gpt-6.2-sol-fixture-alias', name='gpt-6.2-sol', canonical_id='gpt-6.2-sol'),
            ])).encode()
        self.send_response(401 if fixture == 'unauthorized' else 200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers['Content-Length']))
        if self.path == '/v1/responses':
            request = json.loads(body)
            self.server.response_requests.append(request)
            self.server.response_headers.append(self.headers.get('X-Fixture-Project'))
            self.server.response_agents.append(self.headers.get_all('User-Agent'))
            if request.get('tools'):
                items = [dict(type='function_call', name='dl_connection_probe', arguments='{}')]
            else:
                items = [dict(type='message', content=[dict(type='output_text', text='OK')])]
            response = dict(status='completed', output=items)
            if request.get('stream'):
                data = f'data: {json.dumps(dict(type="response.completed", response=response))}\n\n'.encode()
                content_type = 'text/event-stream'
            else:
                data = json.dumps(response).encode()
                content_type = 'application/json'
            self.send_response(200)
            self.send_header('Content-Type', content_type)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if self.path == '/v1/chat/completions':
            request = json.loads(body)
            self.server.probe_requests.append(request)
            self.server.probe_agents.append(self.headers.get_all('User-Agent'))
            if not request.get('stream') and not request.get('tools'):
                self.server.release_plain_probe.wait(timeout=10)
            status = 200
            choice = dict(message=dict(content='OK'), finish_reason='stop')
            if request.get('tools'):
                choice = dict(message=dict(tool_calls=[dict(type='function', function=dict(
                    name='dl_connection_probe', arguments='{}'))]), finish_reason='tool_calls')
            if request['model'] == 'truncated-stream' and request.get('tools'):
                status = 422
                detail = 'Fixture upstream: tools disabled ' + 'long detail ' * 1500
                data = json.dumps(dict(error=dict(message=detail))).encode()
                content_type = 'application/json'
            elif request.get('stream'):
                parts = [json.dumps(dict(choices=[dict(delta=dict(content='OK'), finish_reason=None)])),
                         json.dumps(dict(choices=[dict(delta={}, finish_reason='stop')]))]
                if request['model'] != 'truncated-stream':
                    parts.append('[DONE]')
                data = ''.join(f'data: {part}\r\n\r\n' for part in parts).encode()
                content_type = 'text/event-stream'
            else:
                data = json.dumps(dict(choices=[choice])).encode()
                content_type = 'application/json'
            self.send_response(status)
            self.send_header('Content-Type', content_type)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if self.path == '/console/auth/device/code':
            payload = dict(device_code='fixture-open', user_code='OPEN-123', interval=1,
                           verification_uri='/console/device',
                           verification_uri_complete='/console/device?user_code=OPEN-123&client=fixture')
        elif self.path == '/console/auth/device/token':
            payload = (dict(access_token='fixture-open-access', expires_in=600) if self.server.approved.is_set()
                       else dict(error='authorization_pending'))
        elif self.path.endswith('/usercode'):
            payload = dict(device_auth_id='fixture', user_code='FIXTURE-123', interval='1')
        elif self.path.endswith('/deviceauth/token') and not self.server.approved.is_set():
            payload = dict(error='authorization_pending')
        elif self.path.endswith('/deviceauth/token'):
            payload = dict(authorization_code='fixture-code', code_verifier='fixture-verifier')
        elif self.path == '/oauth/token':
            payload = dict(id_token='fixture-id', access_token='fixture-access', refresh_token='fixture-refresh')
        else:
            self.send_error(404)
            return
        data = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class CopilotLogin(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, payload, status=200):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers['Content-Length']))
        if self.path == '/chat/completions':
            assert self.headers['Authorization'] == f'Bearer {self.server.session}'
            assert self.headers['X-Github-Api-Version'] == '2025-04-01'
            request = json.loads(body)
            self.server.inference.append(request)
            choice = dict(message=dict(content='OK'), finish_reason='stop')
            if request.get('tools'):
                choice = dict(message=dict(tool_calls=[dict(type='function', function=dict(
                    name='dl_connection_probe', arguments='{}'))]), finish_reason='tool_calls')
            if request.get('stream'):
                chunk = dict(choices=[dict(delta=dict(content='OK'), finish_reason='stop')])
                data = f'data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n'.encode()
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            else:
                self.reply(dict(choices=[choice]))
            return
        assert self.headers['Accept'] == 'application/json'
        form = parse_qs(body.decode())
        assert form['client_id'] == ['Iv1.b507a08c87ecfe98']
        if self.path == '/login/device/code':
            assert form['scope'] == ['read:user']
            self.reply(dict(device_code='copilot-device', user_code='GITHUB-123', expires_in=900, interval=1))
        elif self.path == '/login/oauth/access_token':
            assert form['device_code'] == ['copilot-device']
            assert form['grant_type'] == ['urn:ietf:params:oauth:grant-type:device_code']
            self.server.logins += 1
            self.reply(dict(access_token=f'github-fixture-{self.server.logins}'))
        else:
            self.send_error(404)

    def do_GET(self):
        assert self.headers['X-Github-Api-Version'] == '2025-04-01'
        if self.path == '/copilot_internal/v2/token':
            assert self.headers['Authorization'] == f'Bearer github-fixture-{self.server.logins}'
            assert self.headers['Editor-Version'] == 'vscode/1.96.2'
            self.server.exchanges += 1
            if self.server.endpoint is None:
                self.reply(dict(message='fixture subscription unavailable'), status=403)
                return
            self.server.session = f'tid={self.server.exchanges};proxy-ep={self.server.endpoint}'
            self.reply(dict(token=self.server.session, expires_at=9999999999))
        elif self.path == '/models':
            assert self.headers['Authorization'] == f'Bearer {self.server.session}'
            self.server.catalogs += 1
            self.reply(dict(data=[dict(id='copilot-fixture')]))
        else:
            self.send_error(404)


def settle(window):
    window.call('render', frames=24)
    return window.labels()


def wait_for(window, label):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        labels = window.labels()
        if label in labels:
            return labels
        time.sleep(0.05)
    raise AssertionError((label, labels))


def enter(window, label, value):
    window.click(label)
    window.call('text', text=value)
    window.labels()


def accessible_node(window, label, *roles):
    def matches(node):
        access = node.get('accessibility') or {}
        if access.get('role') in roles and access.get('label') == label:
            yield node
        for child in node['children']:
            yield from matches(child)

    root = window.call('snapshot')['snapshot']['root']
    node, = matches(root)
    return node


def text_input(window, label):
    return accessible_node(window, label, 'TextInput', 'MultilineTextInput')


def replace_text(window, label, value):
    bounds = text_input(window, label)['bounds']
    y = bounds['y'] + bounds['height'] / 2
    right = bounds['x'] + bounds['width'] - 2
    left = bounds['x'] + 1
    for kind, x in [('move', right), ('press', right), ('move', left), ('release', left)]:
        window.call('input', kind=kind, x=x, y=y, button='left')
        window.call('render', frames=2)
    window.call('text', text=value)
    window.labels()


def count_label(labels, expected):
    return next(label for label in labels if label.replace('\u2068', '').replace('\u2069', '') == expected)


def assert_probe_loading(window, labels):
    def indicators(node):
        access = node.get('accessibility') or {}
        if access.get('role') == 'ProgressIndicator':
            yield access.get('label'), node['bounds']
        for child in node['children']:
            yield from indicators(child)

    root = window.call('snapshot')['snapshot']['root']
    active = count_label(labels, '非流式：测试中…')
    (label, bounds), = indicators(root)
    assert label == active and '测试中…' not in labels, labels
    assert bounds['height'] == bounds['width'] == 32, bounds
    row = labels['非流式']
    assert abs(row['y'] + row['height'] / 2 - (bounds['y'] + bounds['height'] / 2)) <= 1
    assert '—' in labels, labels  # Queued requests are not active yet.


def probe_pending(labels):
    return '—' in labels or any(label.strip('\u2068\u2069').endswith('测试中…') for label in labels)


def assert_auth_card(window, role, name, expected):
    def walk(node):
        yield node
        for child in node['children']:
            yield from walk(child)

    def semantics(node):
        return node.get('accessibility') or {}

    root = window.call('snapshot')['snapshot']['root']
    card = next(n for n in walk(root) if semantics(n).get('label') == name
                and semantics(n).get('role') == role)
    labels = {semantics(n).get('label') for n in walk(card)}
    assert expected <= labels, labels
    return {label: n['bounds'] for n in walk(card)
            if (label := semantics(n).get('label')) is not None and n.get('bounds')}


def model_row_labels(window, model_id):
    def walk(node):
        yield node
        for child in node['children']:
            yield from walk(child)

    root = window.call('snapshot')['snapshot']['root']
    row = next(node for node in walk(root)
               if (node.get('accessibility') or {}).get('label') == model_id
               and node['bounds']['height'] >= 68)
    return {piece for node in walk(row)
            for piece in ((node.get('accessibility') or {}).get('label') or '').split(', ')}


def assert_catalog_search_visible(window, width, height):
    def field_bounds(node, ancestors=()):
        semantics = node.get('accessibility') or {}
        if semantics.get('label') == '输入模型名称筛选' and semantics.get('role') == 'TextInput':
            # The TextInput node is just the editing area; its enclosing
            # layout is the full outlined control, including its border.
            yield next(b for b in reversed(ancestors) if b and b['height'] >= 48)
        for child in node['children']:
            yield from field_bounds(child, (*ancestors, node.get('bounds')))

    root = window.call('snapshot')['snapshot']['root']
    bounds = max(field_bounds(root), key=lambda b: b['height'])
    assert bounds['height'] >= 48, bounds
    assert 0 <= bounds['x'] < bounds['x'] + bounds['width'] <= width, bounds
    assert 0 <= bounds['y'] < bounds['y'] + bounds['height'] <= height - 8, bounds


def provider_option(window, kind):
    def find(node):
        semantics = node.get('accessibility') or {}
        bounds = node.get('bounds')
        if semantics.get('label') == kind and bounds and bounds['height'] >= 60:
            return bounds
        return next((row for child in node['children'] if (row := find(child))), None)

    row = find(window.call('snapshot')['snapshot']['root'])
    assert row, kind
    return row


def choose_provider(window, kind):
    row = provider_option(window, kind)
    # The trailing arrow is decorative; pressing it activates the whole row.
    window.click_bounds(dict(x=row['x'] + row['width'] - 28,
                             y=row['y'], width=0, height=row['height']))
    assert {'配置', '模型'} <= settle(window).keys()


def add_provider(window, kind):
    window.click('添加')
    labels = settle(window)
    kinds = ('OpenAI', 'OpenAI 兼容', 'Anthropic 兼容', 'GitHub Copilot',
             'Codex', 'OpenCode Zen', 'OpenCode Go')
    assert {'添加提供商', *kinds} <= labels.keys(), labels
    assert not {'Codex · API Key', 'Codex · OAuth'} & labels.keys(), labels
    assert all(labels[a]['y'] < labels[b]['y'] for a, b in zip(kinds, kinds[1:])), labels
    choose_provider(window, kind)


def check_short_provider_sheet(window, width):
    window.click('添加')
    settle(window)
    window.call('resize', width=width, height=500)
    labels = settle(window)
    title = labels['添加提供商']
    row = provider_option(window, 'OpenAI')
    x = row['x'] + row['width'] / 2
    y = row['y'] + row['height'] / 2
    for _ in range(3):
        window.call('input', kind='scroll', x=x, y=y, delta_x=0, delta_y=-1200)
        labels = settle(window)
    assert labels['添加提供商'] == title, labels
    last = provider_option(window, 'OpenCode Go')
    assert title['y'] + title['height'] <= last['y'] < last['y'] + last['height'] <= 500 - 8, last
    choose_provider(window, 'OpenCode Go')
    window.call('resize', width=width, height=740)
    settle(window)
    window.click('返回')


def add_manual_model_in_short_sheet(window, width):
    window.click('添加新模型')
    enter(window, '模型 ID', 'qwen-manual')
    window.call('resize', width=width, height=240)
    labels = settle(window)
    label = labels['模型 ID']
    x = label['x'] + label['width'] / 2
    for _ in range(3):
        window.call('input', kind='scroll', x=x, y=220, delta_x=0, delta_y=-500)
        labels = settle(window)
    add = labels['添加']
    assert 0 <= add['y'] < add['y'] + add['height'] <= 240 - 8, add
    window.click('添加')
    window.call('resize', width=width, height=740)
    assert 'qwen-manual' in settle(window)


def check_model_editor(window, width, config_path):
    window.click('模型')
    settle(window)
    before = config_path.read_bytes()
    window.click('fixture-model')
    labels = settle(window)
    assert {'编辑模型', '基本设置', '高级设置', 'Chat Completions', 'Responses', '模型 ID', '模型名称'} <= labels.keys(), labels
    assert not {'拖动手柄', '内置工具', '模型类型'} & labels.keys(), labels
    assert '请在基本设置填写上下文长度，必须为正整数。' in labels
    window.click('确认')
    assert config_path.read_bytes() == before and '编辑模型' in settle(window)
    window.click('Responses')
    window.click('取消')
    assert config_path.read_bytes() == before

    window.click('fixture-model')
    window.click('Responses')
    enter(window, '上下文长度（token，必填）', '131072')
    window.click('高级设置')
    labels = settle(window)
    assert {'温度（可选，0–2）', '最大输出 token 数（可选）', 'User-Agent（可选）', '自定义请求头（JSON）', '自定义 Body（JSON）'} <= labels.keys(), labels
    assert not any(label.startswith(('留空使用', '提供商默认值：')) for label in labels), labels
    assert text_input(window, 'User-Agent（可选）')['accessibility']['value'].startswith('DL/')
    assert {'{{request}}', '{{model}}', '{{provider}}'} <= labels.keys(), labels
    assert '{{session}}' not in labels, labels
    assert labels['{{request}}']['y'] > labels['自定义请求头（JSON）']['y']
    assert labels['自定义 Body（JSON）']['y'] > labels['{{request}}']['y']
    window.click('User-Agent（可选）')
    window.click('{{request}}')
    assert '{{request}}' in text_input(window, 'User-Agent（可选）')['accessibility']['value']
    # Switching tabs drops focus. The next chip click appends to the last
    # template field instead of inserting at a stale cursor.
    window.click('基本设置')
    window.click('高级设置')
    window.click('{{model}}')
    value = text_input(window, 'User-Agent（可选）')['accessibility']['value']
    assert value.endswith('{{model}}'), value
    enter(window, '自定义请求头（JSON）', '{"X-Fixture-Project":"sample"}')
    enter(window, '自定义 Body（JSON）', '{"model":"other"}')
    assert 'Body 必须是 JSON 对象，不可覆盖模型、消息等内置字段。' in settle(window)
    window.click('确认')
    assert config_path.read_bytes() == before and '编辑模型' in settle(window)
    window.click('基本设置')
    window.click('取消')
    window.click('fixture-model')
    window.click('Responses')
    enter(window, '上下文长度（token，必填）', '131072')
    window.click('高级设置')
    replace_text(window, 'User-Agent（可选）', 'DL-Fixture/2.0')
    enter(window, '自定义请求头（JSON）', '{"X-Fixture-Project":"sample","uSeR-aGeNt":"Legacy-Fixture/1.0"}')
    enter(window, '自定义 Body（JSON）', '{"metadata":{"source":"fixture","optional":null}}')
    window.click('基本设置')
    assert 'Responses' in settle(window)
    window.call('resize', width=width, height=460)
    confirm = settle(window)['确认']
    assert confirm['y'] + confirm['height'] <= 460, confirm
    window.click('确认')
    window.call('resize', width=width, height=740)
    assert '编辑模型' not in settle(window)
    persisted = tomllib.loads(config_path.read_text(encoding='utf8'))
    previous = tomllib.loads(before.decode())
    assert persisted['main_model'] == previous['main_model']
    assert persisted['providers'] == previous['providers']
    assert persisted['models']['fixture']['model_id'] == 'fixture-model'
    assert not {'temperature', 'max_completion_tokens'} & persisted['models']['fixture'].keys()
    assert persisted['models']['fixture']['details']['api'] == 'responses'
    assert persisted['models']['fixture']['details']['context_window'] == 131072
    assert persisted['models']['fixture']['details']['user_agent'] == 'DL-Fixture/2.0'
    assert persisted['models']['fixture']['details']['headers'] == {'X-Fixture-Project': 'sample', 'uSeR-aGeNt': 'Legacy-Fixture/1.0'}
    assert json.loads(persisted['models']['fixture']['details']['body_json']) == {'metadata': {'source': 'fixture', 'optional': None}}
    assert persisted['models']['truncated'] == previous['models']['truncated']
    window.click('配置')
    settle(window)


def check_opencode_auth(window, server, config_path, width):
    def assert_actions_start(card, status, first_action):
        # Label bounds can include the button's internal text inset.
        assert 0 <= card[first_action]['x'] - card[status]['x'] <= 24, card

    add_provider(window, 'OpenCode Go')
    assert '接口地址' not in window.labels()
    card = assert_auth_card(window, 'Group', '账号授权', {'尚未授权', '授权'})
    assert_actions_start(card, '尚未授权', '授权')
    if config_path is not None:
        before_login = config_path.read_bytes()
    window.click('授权')
    wait_for(window, 'OPEN-123')
    card = assert_auth_card(window, 'Group', '账号授权', {
        '正在等待授权……', 'OPEN-123', '取消', '复制链接', '确认',
    })
    bounds, status, code = (card[label] for label in ('账号授权', '正在等待授权……', 'OPEN-123'))
    assert status['y'] >= bounds['y'] + 152, card
    assert bounds['x'] < status['x'] < bounds['x'] + 32, card
    assert abs(status['x'] - code['x']) <= 1, card
    assert status['y'] + status['height'] <= code['y'], card
    assert code['y'] + code['height'] < min(card[name]['y'] for name in ('复制链接', '确认', '取消')), card
    assert_actions_start(card, '正在等待授权……', '取消')
    assert card['取消']['x'] < card['复制链接']['x'] < card['确认']['x'], card
    if preview_dir := os.environ.get('DL_AUTH_PREVIEW_DIR'):
        window.call('render', frames=24, out=str(Path(preview_dir, f'opencode-auth-{width}.png')))

    # The left-hand action must stay clickable beside the toolbar, even below
    # the top of its floating surface (previously clipped by the footer).
    window.call('resize', width=width, height=580)
    labels = settle(window)
    toolbar, cancel = (labels[label] for label in ('提供商工具栏', '取消'))
    assert cancel['x'] + cancel['width'] < toolbar['x'], (cancel, toolbar)
    assert toolbar['y'] < cancel['y'] + cancel['height'] / 2 < toolbar['y'] + toolbar['height'], (cancel, toolbar)
    window.click_bounds(cancel)
    wait_for(window, '已取消登录')
    window.click('授权')
    wait_for(window, 'OPEN-123')
    window.call('input', kind='scroll', x=cancel['x'], y=toolbar['y'] + 32,
                delta_x=0, delta_y=-900)
    labels = settle(window)
    assert labels['提供商工具栏'] == toolbar
    assert labels['确认']['y'] + labels['确认']['height'] < toolbar['y'], labels

    server.approved.set()
    window.click('确认')
    wait_for(window, '已授权（待保存）')
    window.call('resize', width=width, height=740)
    settle(window)
    card = assert_auth_card(window, 'Group', '账号授权', {'已授权（待保存）', '重新授权'})
    assert_actions_start(card, '已授权（待保存）', '重新授权')
    if config_path is not None:
        assert config_path.read_bytes() == before_login
    window.click('保存')
    assert '已授权' in settle(window)
    if config_path is not None:
        config = tomllib.loads(config_path.read_text(encoding='utf8'))
        saved = config['providers']['OpenCode Go']
        assert 'base_url' not in saved and Path(saved['auth_file']).is_file()
    window.click('返回')
    assert '搜索提供商' in settle(window)
    if config_path is None:
        window.click('OpenCode Go')
        assert '已授权' in settle(window)
        window.click('重新授权')
        wait_for(window, 'OPEN-123')
        window.click('确认')
        wait_for(window, '已授权')
        window.click('返回')
        assert '搜索提供商' in settle(window)

    add_provider(window, 'OpenCode Zen')
    assert not {'接口地址', '免费模型无需登录即可使用；付费模型需要登录。'} & window.labels().keys()
    window.click('授权')
    wait_for(window, 'OPEN-123')
    window.click('保存')
    if config_path is not None:
        saved = tomllib.loads(config_path.read_text(encoding='utf8'))['providers']['OpenCode Zen']
        assert 'base_url' not in saved and not saved.get('auth_file')
    window.click('取消')
    wait_for(window, '已取消登录')
    window.click('返回')
    assert '搜索提供商' in settle(window)
    server.approved.clear()


def check_memory_oauth(server):
    with tempfile.TemporaryDirectory() as directory:
        marker = Path(directory, 'existing-profile')
        marker.write_bytes(b'untouched')
        address = f'http://127.0.0.1:{server.server_port}'
        env = dict(os.environ, DL_IN_MEMORY='1', DL_DATA_DIR=str(marker),
                   TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='480', TESSERA_HEADLESS_HEIGHT='740',
                   TESSERA_HEADLESS_SCALE_FACTOR='1', DL_CODEX_ISSUER=address,
                   DL_OPENCODE_SERVER=f'{address}/console')
        window = native_flow.Window(env)
        try:
            open_settings(window, compact=True)
            window.click('提供商')
            check_opencode_auth(window, server, None, 480)
            add_provider(window, 'Codex')
            window.click('授权')
            wait_for(window, 'FIXTURE-123')
            server.approved.set()
            window.click('确认')
            wait_for(window, '已授权（待保存）')
            window.click('保存')
            wait_for(window, '已授权')
        finally:
            window.close()
            server.approved.clear()
        window = native_flow.Window(env)
        try:
            open_settings(window, compact=True)
            window.click('提供商')
            assert not {'OpenCode Go', 'OpenCode Zen', 'Codex'} & settle(window).keys()
        finally:
            window.close()
        assert set(Path(directory).iterdir()) == {marker} and marker.read_bytes() == b'untouched'
    print('Memory OAuth: save, reopen editor, reauthorize, restart without credential or workspace files passed')


def check_opencode_protocols(width):
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory, 'config.toml')
        path.write_text('''locale = "zh-CN"
main_model = "go-claude"
[providers.Zen]
type = "open-code-zen"
auth_file = ""
[providers.Go]
type = "open-code-go"
auth_file = ""
[models.go-claude]
provider = "Go"
model_id = "claude-haiku-5-5"
[models.go-claude.details]
api = "chat-completions"
user_agent = "Legacy-Go/1.0"
headers = { "X-Legacy" = "go" }
[models.zen-gpt]
provider = "Zen"
model_id = "gpt-6-luna"
[models.zen-gpt.details]
user_agent = "Legacy-Zen/1.0"
headers = { "X-Legacy" = "zen" }
''', encoding='utf8')
        window = native_flow.Window(dict(os.environ, DL_IN_MEMORY='0', DL_DATA_DIR=directory,
            TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH=str(width), TESSERA_HEADLESS_HEIGHT='740',
            TESSERA_HEADLESS_SCALE_FACTOR='1'))
        try:
            open_settings(window, compact=width < 840)
            window.click('提供商')
            for provider, model, key, preset in [('Go', 'claude-haiku-5-5', 'go-claude', 'Messages'),
                                                 ('Zen', 'gpt-6-luna', 'zen-gpt', 'Responses')]:
                window.click(provider)
                window.click('模型')
                window.click(model)
                labels = settle(window)
                assert {'Chat Completions', 'Responses', 'Messages'} <= labels.keys() and '自动' not in labels, labels
                window.click('高级设置')
                labels = settle(window)
                ua_label, headers_label, body_label = (
                    'User-Agent（可选）', '自定义请求头（JSON）', '自定义 Body（JSON）',
                )
                tokens = ('{{session}}', '{{request}}', '{{model}}', '{{provider}}')
                assert {ua_label, headers_label, body_label, *tokens} <= labels.keys(), labels
                assert 'OpenCode 客户端身份' not in labels, labels
                ua, headers, body = (text_input(window, label) for label in (ua_label, headers_label, body_label))
                assert ua['accessibility']['role'] == 'TextInput'
                assert headers['accessibility']['role'] == body['accessibility']['role'] == 'MultilineTextInput'
                assert ua['accessibility']['disabled'] and headers['accessibility']['disabled']
                assert not body['accessibility']['disabled']
                ua_bounds, headers_bounds, body_bounds = (node['bounds'] for node in (ua, headers, body))
                assert ua_bounds['x'] == headers_bounds['x'] == body_bounds['x']
                assert ua_bounds['width'] == headers_bounds['width'] == body_bounds['width']
                assert headers_bounds['height'] > ua_bounds['height']
                assert ua_bounds['y'] + ua_bounds['height'] <= headers_bounds['y'], (ua_bounds, headers_bounds)
                assert headers_bounds['y'] + headers_bounds['height'] <= body_bounds['y'], (headers_bounds, body_bounds)
                ua_value = ua['accessibility']['value']
                headers_value = headers['accessibility']['value']
                assert ua_value.startswith('opencode/'), ua_value
                assert json.loads(headers_value) == {
                    'x-opencode-client': 'cli',
                    'x-opencode-project': 'global',
                    'x-opencode-request': '{{request}}',
                    'x-opencode-session': '{{session}}',
                }, headers_value
                for label, value in ((ua_label, ua_value), (headers_label, headers_value)):
                    enter(window, label, 'must-not-be-inserted')
                    assert text_input(window, label)['accessibility']['value'] == value
                for token in tokens:
                    assert accessible_node(window, token, 'Button')['accessibility']['disabled'], token
                window.click('{{request}}')
                assert text_input(window, ua_label)['accessibility']['value'] == ua_value
                assert text_input(window, headers_label)['accessibility']['value'] == headers_value
                body_value = {'metadata': {'source': provider}}
                # On the shorter viewport the chip row can push Body below the scroll area.
                window.call('input', kind='scroll', x=headers_bounds['x'] + 4,
                            y=headers_bounds['y'] + 4, delta_x=0, delta_y=-240)
                settle(window)
                enter(window, body_label, json.dumps(body_value))
                assert json.loads(text_input(window, body_label)['accessibility']['value']) == body_value
                window.click('基本设置')
                labels = settle(window)
                # A selected option is a no-op; saving should not materialize an override.
                window.click(preset)
                window.click('确认')
                assert '编辑模型' not in settle(window)
                saved = tomllib.loads(path.read_text(encoding='utf8'))['models'][key]
                assert 'opencode_api' not in saved['details'], saved
                assert not {'user_agent', 'headers'} & saved['details'].keys(), saved
                assert json.loads(saved['details']['body_json']) == body_value, saved
                window.click(model)
                window.click('Chat Completions')
                window.click('确认')
                assert '编辑模型' not in settle(window)
                saved = tomllib.loads(path.read_text(encoding='utf8'))['models'][key]
                assert saved['details']['opencode_api'] == 'chat-completions', saved
                window.click('返回')
                settle(window)
        finally:
            window.close()
    print(f'OpenCode at {width}px: disabled request fields and chips, editable Body and protocol override passed')


def check_floating_toolbar_lists(width):
    height = 500
    with tempfile.TemporaryDirectory() as directory:
        providers = [f'provider-{i:02}' for i in range(12)]
        models = [f'model-{i:02}' for i in range(12)]
        config = ['locale = "zh-CN"', f'main_model = "{models[0]}"']
        for provider in providers:
            config.extend([f'[providers.{provider}]', 'type = "openai"', 'api_key = ""'])
        for model in models:
            config.extend([f'[models.{model}]', f'provider = "{providers[-1]}"', f'model_id = "{model}"'])
        Path(directory, 'config.toml').write_text('\n'.join(config), encoding='utf8')
        window = native_flow.Window(dict(os.environ, DL_IN_MEMORY='0', DL_DATA_DIR=directory,
            TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH=str(width), TESSERA_HEADLESS_HEIGHT='740',
            TESSERA_HEADLESS_SCALE_FACTOR='1'))
        try:
            open_settings(window, compact=width < 840)
            window.click('提供商')
            window.call('resize', width=width, height=height)
            for toolbar_label, last_item, next_label in (
                ('提供商工具栏', providers[-1], '配置'), ('模型工具栏', models[-1], '编辑模型'),
            ):
                labels = settle(window)
                assert last_item not in labels, labels
                toolbar = labels[toolbar_label]
                # Once the tail is measured, a further wheel step can reach
                # the actual end rather than the list's initial estimate.
                for _ in range(2):
                    window.call('input', kind='scroll', x=toolbar['x'] - 32, y=toolbar['y'] + 32,
                                delta_x=0, delta_y=-1200)
                    labels = settle(window)
                assert labels[toolbar_label] == toolbar
                row = provider_option(window, last_item)
                assert row['y'] + row['height'] <= toolbar['y'], (row, toolbar)
                window.click_bounds(row)
                assert next_label in settle(window)
                if next_label == '配置':
                    window.click('模型')
        finally:
            window.close()
    print(f'Floating toolbars at {width}×{height}px: last provider and model scroll clear and open')


def check_copilot(width, memory):
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(('127.0.0.1', 0), CopilotLogin) as server:
        server.logins = server.exchanges = server.catalogs = 0
        server.endpoint = None
        server.inference = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        path = Path(directory, 'config.toml')
        if not memory:
            path.write_text('locale = "zh-CN"\n', encoding='utf8')
        env = dict(os.environ, DL_IN_MEMORY=str(int(memory)), DL_DATA_DIR=directory,
                   DL_COPILOT_FIXTURE_PORT=str(server.server_port), TESSERA_HEADLESS='1',
                   TESSERA_HEADLESS_WIDTH=str(width), TESSERA_HEADLESS_HEIGHT='740',
                   TESSERA_HEADLESS_SCALE_FACTOR='1')
        window = native_flow.Window(env)
        try:
            open_settings(window, compact=width < 840)
            window.click('提供商')
            add_provider(window, 'GitHub Copilot')
            assert not {'API 密钥', 'GitHub 令牌', '接口地址'} & settle(window).keys()
            card = assert_auth_card(window, 'Group', '账号授权', {'尚未授权', '授权'})
            assert card['尚未授权']['y'] > card['账号授权']['y'] + 152, card
            before = path.read_bytes() if not memory else None
            window.click('授权')
            wait_for(window, 'GITHUB-123')
            assert server.logins == server.exchanges == 0
            window.click('确认')
            wait_for(window, '已授权（待保存）')
            assert server.logins == 1 and server.exchanges == 0, 'login must not exchange Copilot sessions'
            if not memory:
                assert path.read_bytes() == before and not list(Path(directory).glob('oauth/*.json'))
            window.click('保存')
            wait_for(window, '已授权')
            assert server.exchanges == 0
            if not memory:
                saved = tomllib.loads(path.read_text(encoding='utf8'))['providers']['GitHub Copilot']
                assert not {'github_token', 'base_url'} & saved.keys(), saved.keys()
                assert json.loads(Path(saved['auth_file']).read_text())['credential']['access_token'] == 'github-fixture-1'

            window.click('模型')
            window.click('探测模型列表')
            wait_for(window, 'GitHub Copilot 令牌接口返回 HTTP \u2068403\u2069。')
            assert server.catalogs == 0
            settle(window)
            # Untrusted exchange metadata fails before any catalog request.
            server.endpoint = 'proxy.business.githubcopilot.com.example.invalid'
            window.click('刷新模型列表')
            wait_for(window, 'GitHub Copilot 未返回可用的会话令牌。')
            assert server.catalogs == 0
            settle(window)
            server.endpoint = 'proxy.business.githubcopilot.com'
            window.click('刷新模型列表')
            wait_for(window, 'copilot-fixture')
            window.click('copilot-fixture')
            window.click_bounds(dict(x=4, y=4, width=0, height=0))
            settle(window)
            window.click('配置')
            window.click('测试连接')
            window.click('选择模型')
            window.click('copilot-fixture')
            previous = server.exchanges
            window.click('测试')
            wait_for(window, '通过')
            deadline = time.monotonic() + 15
            while len(server.inference) < 3 and time.monotonic() < deadline:
                time.sleep(0.05)
            labels = settle(window)
            assert len(server.inference) == 3 and '不通过' not in labels, labels
            assert server.exchanges == previous + 1
            window.click('取消')
            window.click('重新授权')
            wait_for(window, 'GITHUB-123')
            window.click('确认')
            wait_for(window, '已授权')
            assert server.logins == 2 and server.exchanges == previous + 1
            if memory:
                assert not list(Path(directory).iterdir())
            else:
                renewed = tomllib.loads(path.read_text(encoding='utf8'))['providers']['GitHub Copilot']
                assert renewed['auth_file'] != saved['auth_file']
                assert json.loads(Path(renewed['auth_file']).read_text())['credential']['access_token'] == 'github-fixture-2'
        finally:
            window.close()
            server.shutdown()
    print(f'Copilot at {width}px ({"memory" if memory else "disk"}): fixed client, independent OAuth, session exchange and probe passed')


def run(width, server):
    with tempfile.TemporaryDirectory() as directory:
        config_path = Path(directory, 'config.toml')
        config_path.write_text('''locale = "zh-CN"
main_model = "default"

[providers.openai]
type = "openai"
api_key = ""
base_url = "__FIXTURE__/v1"

[providers."连接兼容"]
type = "openai-compatible"
base_url = ""
api_key = ""

[models.default]
provider = "openai"
model_id = "gpt-4.1"
temperature = 1.0
max_completion_tokens = 8192

[models.fixture]
provider = "连接兼容"
model_id = "fixture-model"

[models.truncated]
provider = "连接兼容"
model_id = "truncated-stream"
'''.replace('__FIXTURE__', f'http://127.0.0.1:{server.server_port}'), encoding='utf8')
        window = native_flow.Window(dict(os.environ, DL_IN_MEMORY='0', DL_DATA_DIR=directory,
            TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH=str(width), TESSERA_HEADLESS_HEIGHT='740',
            TESSERA_HEADLESS_SCALE_FACTOR='1', DL_CODEX_ISSUER=f'http://127.0.0.1:{server.server_port}',
            DL_OPENCODE_SERVER=f'http://127.0.0.1:{server.server_port}/console'))
        try:
            open_settings(window, compact=width < 840)
            window.click('提供商')
            labels = window.labels()
            assert labels['添加']['y'] > 640 and labels['清空']['y'] > 640, labels
            window.click('openai')
            window.click('模型')
            window.click('gpt-4.1')
            labels = settle(window)
            assert '1047576' in str(window.call('snapshot'))
            assert not {'Chat Completions', 'Responses', '请在基本设置填写上下文长度，必须为正整数。'} & labels.keys(), labels
            window.click('高级设置')
            labels = settle(window)
            assert text_input(window, '最大输出 token 数（可选）')['accessibility']['value'] == '32768'
            assert text_input(window, 'User-Agent（可选）')['accessibility']['value'].startswith('DL/')
            initialized = tomllib.loads(config_path.read_text(encoding='utf8'))['models']['default']
            assert initialized['max_completion_tokens'] == 32768 and 'temperature' not in initialized
            assert '8192' not in str(window.call('snapshot'))
            # Whitespace is treated as empty, including after saving and reopening.
            for label in ('最大输出 token 数（可选）', 'User-Agent（可选）'):
                replace_text(window, label, ' ')
            window.click('确认')
            assert '编辑模型' not in settle(window)
            cleared = tomllib.loads(config_path.read_text(encoding='utf8'))['models']['default']
            assert 'max_completion_tokens' not in cleared and 'user_agent' not in cleared['details']
            window.click('gpt-4.1')
            window.click('高级设置')
            settle(window)
            for label in ('最大输出 token 数（可选）', 'User-Agent（可选）'):
                assert not text_input(window, label)['accessibility'].get('value')
            window.click('关闭模型编辑')
            window.click('配置')
            window.click('测试连接')
            start = len(server.probe_requests)
            window.click('测试')
            wait_for(window, '通过')
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and probe_pending(window.labels()):
                time.sleep(0.05)
            sent = server.probe_requests[start:]
            assert len(sent) == 3 and all('max_completion_tokens' not in body and 'temperature' not in body for body in sent), sent
            assert server.probe_agents[start:] == [None] * 3
            window.click('取消')
            window.click('删除')
            assert '此提供商包含当前默认模型，无法删除。' in window.labels()
            window.click('取消')
            window.click('返回')

            check_short_provider_sheet(window, width)
            add_provider(window, 'OpenAI 兼容')
            assert '保存配置' not in window.labels()
            window.click('测试连接')
            assert '此提供商没有可用于测试的模型。' in window.labels()
            window.click('取消')
            window.click('模型')
            window.click('探测模型列表')
            wait_for(window, '未填写接口地址。')
            window.click_bounds(dict(x=4, y=4, width=0, height=0))
            settle(window)
            window.click('返回')

            window.click('连接兼容')
            base = f'http://127.0.0.1:{server.server_port}/v1'
            enter(window, '接口地址', base)
            window.click('保存')
            assert '已保存配置' not in settle(window)
            assert tomllib.loads(config_path.read_text(encoding='utf8'))['providers']['连接兼容']['base_url'] == base
            enter(window, '接口地址', '/unsaved')
            before_probe = config_path.read_bytes()
            window.click('模型')
            labels = settle(window)
            assert {'配置', '模型', '探测模型列表', '添加新模型', 'fixture-model', 'truncated-stream'} <= labels.keys(), labels
            assert not {'接口地址', '测试连接', '保存'} & labels.keys(), labels
            assert '能力未知' not in labels, labels
            assert config_path.read_bytes() == before_probe
            server.catalog_fixture = 'unauthorized'
            window.click('探测模型列表')
            settle(window)
            wait_for(window, 'HTTP \u2068401\u2069：模型列表接口未通过身份验证。')
            assert 'fixture-private-response' not in str(window.call('snapshot'))
            server.catalog_fixture = 'invalid-json'
            window.click('刷新模型列表')
            wait_for(window, '模型列表接口返回了无效的 JSON。')
            assert 'fixture-private-response' not in str(window.call('snapshot'))
            server.catalog_fixture = 'reference-openai'
            window.click('刷新模型列表')
            wait_for(window, 'gpt-6-astra')
            for model_id in ('gpt-5.6-sol', 'gpt-6-astra', 'gpt-6.1-sol', 'gpt-6.2-astra', 'gpt-6.2-sol'):
                assert '图片输入' in model_row_labels(window, model_id), model_id
            server.catalog_fixture = 'reference-prefixed'
            window.click('刷新模型列表')
            wait_for(window, 'private-fixture/gpt-6-astra')
            restricted = model_row_labels(window, 'boundless/gpt-5.6-sol')
            assert '文本输入' in restricted and '图片输入' not in restricted, restricted
            assert '图片输入' in model_row_labels(window, 'dothoosh/gpt-6.2-astra')
            assert '图片输入' in model_row_labels(window, 'openai/gpt-6-astra')
            assert '能力未知' in model_row_labels(window, 'private-fixture/gpt-6-astra')
            server.catalog_fixture = 'reference'
            window.click('刷新模型列表')
            wait_for(window, 'gpt-6.2-sol-fixture-alias')
            settle(window)
            fallback = {'文本输入', '文本输出', '图片输入', '工具调用', '推理'}
            assert fallback <= model_row_labels(window, 'gpt-6.2-sol')
            override = model_row_labels(window, 'gpt-6.2-astra')
            assert '音频输入' in override and not fallback & override, override
            unknown = model_row_labels(window, 'gpt-6.2-sol-fixture-alias')
            assert '能力未知' in unknown and not fallback & unknown, unknown
            server.catalog_fixture = 'ok'
            window.click('刷新模型列表')
            wait_for(window, 'gemini-fixture')
            labels = settle(window)
            caps = {'图片输入', '工具调用', '推理'}
            assert {'可用模型', '刷新模型列表', '输入模型名称筛选', '能力未知'} <= labels.keys(), labels
            assert caps <= model_row_labels(window, 'deepseek-fixture')
            assert count_label(labels, '全选（3）')
            assert labels['gemini-fixture']['y'] < labels['输入模型名称筛选']['y'] < 740, labels
            assert_catalog_search_visible(window, width, 740)
            assert '能力未知' in model_row_labels(window, 'gemini-fixture')
            assert config_path.read_bytes() == before_probe
            window.click('deepseek-fixture')
            assert '已添加此模型' not in model_row_labels(window, 'gemini-fixture')
            assert count_label(settle(window), '全选（2）')
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert config['providers'] == tomllib.loads(before_probe.decode())['providers']
            assert config['models']['连接兼容/deepseek-fixture']['model_id'] == 'deepseek-fixture'
            window.call('resize', width=width, height=500)
            settle(window)
            assert_catalog_search_visible(window, width, 500)
            window.call('resize', width=width, height=740)
            settle(window)
            previous = server.catalog_calls
            window.click('刷新模型列表')
            assert count_label(settle(window), '全选（2）')
            assert server.catalog_calls == previous + 1
            window.click(count_label(window.labels(), '全选（2）'))
            assert count_label(settle(window), '全选（0）')
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert {'gemini-fixture', 'vision-fixture'} <= {m['model_id'] for m in config['models'].values()}
            # A committed row stays checked; clicking it must not delete or re-save.
            after_batch = config_path.read_bytes()
            window.click('deepseek-fixture')
            assert config_path.read_bytes() == after_batch
            enter(window, '输入模型名称筛选', 'no-model-has-this-id')
            assert '没有匹配的模型。' in settle(window)
            window.click_bounds(dict(x=4, y=4, width=0, height=0))
            labels = settle(window)
            assert 'deepseek-fixture' in labels and '已保存模型' not in labels, labels
            add_manual_model_in_short_sheet(window, width)
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert config['providers'] == tomllib.loads(before_probe.decode())['providers']
            assert config['models']['连接兼容/qwen-manual']['model_id'] == 'qwen-manual'
            window.click('配置')
            assert '接口地址' in settle(window)
            snapshot = str(window.call('snapshot'))
            assert '/unsaved' in snapshot, [label for label in window.labels() if 'unsaved' in label or '127.0.0.1' in label]
            # Discard provider-field edits, not the individually committed models.
            window.click('返回')
            window.click('放弃修改')
            window.click('连接兼容')
            before_probe = config_path.read_bytes()
            for model in ('fixture-model', 'truncated-stream'):
                window.click('测试连接')
                assert {'非流式', '流式', '工具调用'} <= window.labels().keys()
                window.click('选择模型')
                window.click(model)
                start = len(server.probe_requests)
                if model == 'fixture-model':
                    server.release_plain_probe.clear()
                    try:
                        window.click('测试')
                        assert_probe_loading(window, settle(window))
                    finally:
                        server.release_plain_probe.set()
                else:
                    window.click('测试')
                deadline = time.monotonic() + 15
                while time.monotonic() < deadline:
                    labels = window.labels()
                    if len(server.probe_requests) >= start + 3 and not probe_pending(labels):
                        break
                else:
                    raise AssertionError(labels)
                assert '通过' in labels and ('不通过' in labels) == (model == 'truncated-stream'), labels
                assert not any('Fixture upstream' in label or 'completion event' in label for label in labels)
                detail_checks = [('非流式', '通过', 'HTTP 200', '"content": "OK"')]
                if model == 'truncated-stream':
                    detail_checks += [('流式', '不通过', 'HTTP 200', 'data:'),
                                      ('工具调用', '不通过', 'HTTP 422', 'Fixture upstream: tools disabled')]
                for check, verdict, status, marker in detail_checks:
                    start_label = count_label(labels, f'{check}：{verdict}')
                    window.click(start_label)
                    shown = settle(window)
                    assert status in shown and any(marker in label for label in shown), list(shown)[:15]
                    assert {start_label, '选择模型', '测试', '取消'} <= shown.keys()
                    assert shown[start_label] == labels[start_label], (shown[start_label], labels[start_label])
                    if check == '流式':
                        assert 'Stream ended without a completion event' in shown, shown
                    if check == '工具调用':
                        assert '响应内容仅显示已读取的部分。' in shown, list(shown)[:15]
                    window.click('关闭返回内容')
                    labels = settle(window)
                    assert start_label in labels and status not in labels
                checks = server.probe_requests[start:]
                assert all(len(agents) == 1 and agents[0].startswith('DL/') for agents in server.probe_agents[start:])
                assert len(checks) == 3 and all(body['model'] == model for body in checks), checks
                assert [body['stream'] for body in checks] == [False, True, False]
                assert config_path.read_bytes() == before_probe
                window.click('取消')
            check_model_editor(window, width, config_path)
            before_probe = config_path.read_bytes()
            window.click('测试连接')
            window.click('选择模型')
            window.click('fixture-model')
            start = len(server.response_requests)
            window.click('测试')
            wait_for(window, '通过')
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and probe_pending(window.labels()):
                time.sleep(0.05)
            assert len(server.response_requests) == start + 3
            assert [req['stream'] for req in server.response_requests[start:]] == [False, True, False]
            assert all('input' in req and 'messages' not in req for req in server.response_requests[start:])
            assert all(req['metadata'] == {'source': 'fixture', 'optional': None} for req in server.response_requests[start:])
            assert server.response_headers[start:] == ['sample'] * 3
            assert server.response_agents[start:] == [['DL-Fixture/2.0']] * 3
            assert '失败' not in window.labels()
            assert config_path.read_bytes() == before_probe
            window.click('取消')
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert config['main_model'] == 'default'
            assert config['providers']['连接兼容']['base_url'] == base
            assert {key: config['models'][key]['model_id'] for key in ('fixture', 'truncated')} == {
                'fixture': 'fixture-model', 'truncated': 'truncated-stream',
            }
            assert {'deepseek-fixture', 'qwen-manual'} <= {model['model_id'] for model in config['models'].values()}
            window.click('返回')
            enter(window, '搜索提供商', '兼容')
            assert 'openai' not in window.labels()
            window.click('连接兼容')
            window.click('删除')
            dialog = settle(window)
            assert any(label.startswith('删除「') for label in dialog)
            window.click('取消')
            assert '配置' in window.labels()
            assert config_path.read_bytes() == before_probe
            window.click('删除')
            window.click('删除')
            assert '没有匹配的提供商' in window.labels()
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert list(config['providers']) == ['openai'] and list(config['models']) == ['default']

            if width < 840:
                add_provider(window, 'Codex')
                assert '接口地址' not in window.labels()
                card = assert_auth_card(window, 'Group', '账号授权', {'尚未授权', '授权'})
                assert not {'点击卡片登录', '重新授权', '确认', '复制链接', '取消'} & card.keys(), card
                before_login = config_path.read_bytes()
                window.click('授权')
                wait_for(window, 'FIXTURE-123')
                card = assert_auth_card(window, 'Group', '账号授权', {
                    'FIXTURE-123', '正在等待授权……', '复制链接', '确认', '取消',
                })
                assert '复制设备码' not in card, card
                code = card['FIXTURE-123']
                bounds = card['账号授权']
                status = card['正在等待授权……']
                assert status['y'] + status['height'] <= code['y'], card
                assert status['y'] >= bounds['y'] + 152, card
                assert bounds['x'] < status['x'] < bounds['x'] + 32, card
                assert abs(status['x'] - code['x']) <= 1, card
                assert code['y'] + code['height'] < min(card[name]['y'] for name in ('复制链接', '确认', '取消')), card
                copy_target = count_label(card, '复制设备码 FIXTURE-123')
                assert card[copy_target]['height'] >= 48, card
                window.click('FIXTURE-123')
                assert '正在等待授权……' in settle(window)
                window.click('取消')
                wait_for(window, '已取消登录')
                card = assert_auth_card(window, 'Group', '账号授权', {'已取消登录', '授权'})
                assert '尚未授权' not in card, card
                window.click('授权')
                wait_for(window, 'FIXTURE-123')
                server.approved.set()
                window.click('确认')
                wait_for(window, '正在验证授权……')
                wait_for(window, '已授权（待保存）')
                assert_auth_card(window, 'Group', '账号授权', {'已授权（待保存）', '重新授权'})
                assert config_path.read_bytes() == before_login
                assert not list(Path(directory).glob('oauth/*.json'))
                window.click('保存')
                assert '已授权' in settle(window)
                config = tomllib.loads(config_path.read_text(encoding='utf8'))
                saved = config['providers']['Codex']
                assert 'base_url' not in saved and Path(saved['auth_file']).is_file()
                enter(window, '名称', '-draft')
                window.click('重新授权')
                wait_for(window, 'FIXTURE-123')
                window.click('确认')
                wait_for(window, '已授权')
                renewed = tomllib.loads(config_path.read_text(encoding='utf8'))
                assert set(renewed['providers']) == set(config['providers'])
                assert renewed['providers']['Codex']['auth_file'] != saved['auth_file']
                window.click('返回')
                window.click('放弃修改')
                assert '搜索提供商' in settle(window)

            check_opencode_auth(window, server, config_path, width)

            # The active search hides OpenAI, but Clear applies to the entire list.
            assert 'openai' not in window.labels()
            before_clear = config_path.read_bytes()
            window.click('清空')
            assert '清空所有提供商？' in window.labels()
            assert config_path.read_bytes() == before_clear
            window.click('取消')
            assert '确认清空' not in window.labels()
            assert config_path.read_bytes() == before_clear
            window.click('清空')
            window.click('确认清空')
            assert {'已清空提供商', '还没有提供商'} <= window.labels().keys()
            config = tomllib.loads(config_path.read_text(encoding='utf8'))
            assert not config['providers'] and not config['models'] and not config['main_model']
            window.click('清空')
            assert '确认清空' not in window.labels()
        finally:
            window.close()
    print(f'Providers at {width}px: model selection and connection probes, save, confirmed delete and clear passed')


if __name__ == '__main__':
    if len(sys.argv) == 2:
        native_flow.BIN = Path(sys.argv[1]).resolve()
    with ThreadingHTTPServer(('127.0.0.1', 0), DeviceLogin) as server:
        server.approved = threading.Event()
        server.release_plain_probe = threading.Event()
        server.release_plain_probe.set()
        server.probe_requests = []
        server.probe_agents = []
        server.response_requests = []
        server.response_headers = []
        server.response_agents = []
        server.catalog_calls = 0
        server.catalog_fixture = 'ok'
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(1100, server)
            run(480, server)
            check_opencode_protocols(1100)
            check_opencode_protocols(480)
            check_floating_toolbar_lists(1100)
            check_floating_toolbar_lists(480)
            check_memory_oauth(server)
            check_copilot(1100, memory=False)
            check_copilot(480, memory=True)
        finally:
            server.shutdown()
