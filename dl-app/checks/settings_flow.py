"""Exercise the adaptive Settings routes in the actual headless app."""
import os
import re
import sqlite3
import struct
import sys
import tempfile
import zlib
from contextlib import closing
from pathlib import Path

import native_flow


def open_settings(window, compact, name='用户'):
    if compact:
        window.click('打开侧栏')
        window.call('render', frames=24)
    labels = window.labels()
    menu = next(label for label in labels
                if re.sub('[\u2066-\u2069]', '', label) == f'{name}，资料菜单')
    window.click_bounds(labels[menu])
    window.click('设置')
    labels = window.labels()
    assert {'设置', '返回', '通用设置', '模型与服务', '用户', '提供商', '默认模型',
            '设置各功能的默认模型与提示词',
            '亮色与暗色', '跟随系统', '亮色', '暗色', '偏好设置'} <= labels.keys(), labels
    assert (labels['通用设置']['y'] < labels['亮色与暗色']['y']
            < labels['偏好设置']['y'] < labels['用户']['y']), labels
    assert labels['跟随系统']['height'] == labels['亮色']['height'], labels
    assert '给 Core 的消息' not in labels
    assert ('选择左侧的一项设置' in labels) != compact


def resize(window, width):
    window.call('resize', width=width, height=740)
    return window.labels()


def check_collapsing_title(window, width):
    window.call('resize', width=width, height=640)
    window.labels()

    def scroll(delta):
        window.call('input', kind='scroll', x=width * 3 // 4, y=360,
                    delta_x=0, delta_y=delta)
        window.call('render', frames=34)
        return window.labels()

    title = '偏好设置'
    window.click(title)
    expanded = window.labels()
    collapsed = scroll(-180)
    assert collapsed[title]['y'] < expanded[title]['y'], collapsed
    assert collapsed[title]['height'] < expanded[title]['height'], collapsed
    assert collapsed['聊天字号']['y'] < expanded['聊天字号']['y'], collapsed
    assert collapsed['返回'] == expanded['返回'], collapsed
    # The group's accessible bounds include the heading's inner padding.
    assert abs(expanded[title]['x'] - expanded['外观']['x']) <= 1, expanded
    if width >= 840:
        assert collapsed['设置'] == expanded['设置'], collapsed
        assert collapsed[title]['x'] == expanded[title]['x'], collapsed
    else:
        back = collapsed['返回']
        assert collapsed[title]['x'] >= back['x'] + back['width'], collapsed
    assert scroll(1200)[title] == expanded[title]
    scroll(-180)
    window.click('返回')

    window.click('提供商')
    short_title = window.labels()['提供商']
    assert scroll(-180)['提供商'] == short_title
    window.click('返回')
    resize(window, width)
    print(f'Settings at {width}px: collapsing title, pinned Back, short page stays expanded')


def click_switch(window, label):
    def find(node):
        acc = node.get('accessibility') or {}
        if acc.get('label') == label and acc.get('role') == 'Switch':
            return node['bounds']
        for child in node['children']:
            found = find(child)
            if found:
                return found
    window.labels()
    bounds = find(window.call('snapshot')['snapshot']['root'])
    assert bounds, label
    window.click_bounds(bounds)


def fixture_avatar():
    def chunk(kind, data):
        return (struct.pack('!I', len(data)) + kind + data
                + struct.pack('!I', zlib.crc32(kind + data)))

    return (b'\x89PNG\r\n\x1a\n'
            + chunk(b'IHDR', struct.pack('!IIBBBBB', 256, 256, 8, 6, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress((b'\0' + b'\xec\x53\x30\xff' * 256) * 256))
            + chunk(b'IEND', b''))


def run():
    with tempfile.TemporaryDirectory() as data:
        env = dict(os.environ, DL_IN_MEMORY='0', DL_DATA_DIR=data, TESSERA_HEADLESS='1',
                   TESSERA_HEADLESS_WIDTH='1100', TESSERA_HEADLESS_HEIGHT='740',
                   TESSERA_HEADLESS_SCALE_FACTOR='1')
        config = Path(data, 'config.toml')
        legacy_appearance = Path(data, 'appearance-mode')
        legacy_appearance.write_text('light', encoding='ascii')
        window = native_flow.Window(env)
        try:
            window.click('新建会话')
            window.click('给 Core 的消息')
            window.call('text', text='Draft survives settings')
            initial = config.read_bytes()
            open_settings(window, compact=False)
            check_collapsing_title(window, 1100)
            check_collapsing_title(window, 1500)
            resize(window, 1100)
            window.click('暗色')
            window.click('偏好设置')
            labels = window.labels()
            assert labels['用户']['x'] < labels['偏好设置']['x'], labels
            assert {'莫奈基色', '16 dp', '聊天字号', '代码块自动换行'} <= labels.keys(), labels
            window.click('#387858')
            window.click('聊天字号')
            labels = window.labels()
            assert '应用字号' not in labels and '应用基色' not in labels
            font_size = next(int(label.split()[0]) for label in labels if label.endswith(' dp'))
            assert font_size > 16, labels
            for toggle in ('显示用户头像', '显示 Agent 头像', '代码块自动换行'):
                click_switch(window, toggle)
            window.click('用户')
            labels = window.labels()
            assert labels['提供商']['x'] < labels['用户']['x'], labels
            assert {'本地资料', '选择图片', '显示名称'} <= labels.keys(), labels
            assert '头像' not in labels, labels
            assert labels['选择图片']['width'] == labels['选择图片']['height'] == 72, labels
            choices = ['默认头像（不用图片）', '轨道头像', '弧线头像', '菱形头像', '花瓣头像']
            assert all(labels[left]['x'] < labels[right]['x'] for left, right in zip(choices, choices[1:])), labels
            avatar_bottom = labels['选择图片']['y'] + labels['选择图片']['height']
            for choice in choices:
                tile = labels[choice]
                assert tile['width'] == tile['height'] == 36, tile
                assert tile['y'] + tile['height'] == avatar_bottom, (choice, labels)
            assert '最多 40 个字符。' in labels and '移除图片' not in labels, labels
            assert '4096' not in str(window.call('snapshot')), labels
            window.click('显示名称')
            window.call('text', text='  林悦  ')
            window.labels()
            window.call('text', text='名' * 41)
            labels = window.labels()
            assert '请输入不超过 40 个字符的单行名称，不含控制字符。' in labels, labels
            window.click('花瓣头像')
            window.click('提供商')
            labels = window.labels()
            assert labels['用户']['x'] < labels['提供商']['x'], labels
            labels = resize(window, 839)
            assert '提供商' in labels and '通用设置' not in labels, labels
            labels = resize(window, 840)
            assert labels['用户']['x'] < labels['提供商']['x'], labels
            window.click('默认模型')
            labels = window.labels()
            assert labels['用户']['x'] < labels['默认模型']['x'], labels
            assert '搜索提供商' not in labels
            labels = resize(window, 839)
            assert '默认模型' in labels and '通用设置' not in labels, labels
            labels = resize(window, 840)
            assert labels['用户']['x'] < labels['默认模型']['x'], labels
            window.click('返回')
            assert '选择左侧的一项设置' in window.labels()
            window.click('返回')
            assert 'Session 2' in window.labels()
            assert 'Draft survives settings' in str(window.call('snapshot'))
            assert config.read_bytes() == initial
            assert legacy_appearance.read_text(encoding='ascii') == 'light'
            print('Expanded settings: siblings replace, resize retains section, Back restores workspace and draft')
        finally:
            window.close()

        with closing(sqlite3.connect(Path(data, 'dl.sqlite'))) as db:
            committed = db.execute('SELECT theme_mode, monet_seed, chat_font_size_dp, '
                                   'show_user_avatar, show_agent_avatar, wrap_code_blocks '
                                   'FROM frontend_settings WHERE singleton = 1').fetchone()
            assert db.execute('SELECT display_name, avatar_png, avatar_preset FROM user_profile').fetchone() == ('林悦', None, 'bloom')
            # Seed a normalized PNG to exercise preview and removal without an OS dialog.
            db.execute('UPDATE user_profile SET avatar_png = ?, avatar_preset = NULL', (fixture_avatar(),))
            db.commit()
        assert committed == ('dark', 0x387858, font_size, 1, 0, 0), committed

        window = native_flow.Window(dict(env, TESSERA_HEADLESS_WIDTH='480'))
        try:
            # The compact workspace toolbar can create a session without opening the sidebar.
            window.click('新建会话')
            assert 'Session 3' in window.labels()
            open_settings(window, compact=True, name='林悦')
            check_collapsing_title(window, 480)
            check_collapsing_title(window, 720)
            resize(window, 480)
            for label in ('亮色', '跟随系统'):
                window.click(label)
                assert '设置' in window.labels()
            for section, description in (('偏好设置', '主题、界面与常规设置'),
                                         ('用户', '设置个性化信息'), ('提供商', '配置 AI 提供商'),
                                         ('默认模型', '设置各功能的默认模型与提示词')):
                window.click(section)
                labels = window.labels()
                assert section in labels and '通用设置' not in labels, labels
                assert description not in labels, labels
                if section == '偏好设置':
                    assert f'{font_size} dp' in labels, labels
                elif section == '用户':
                    assert '林悦' in str(window.call('snapshot')), labels
                    assert {'更换图片', '默认头像（不用图片）', '显示名称'} <= labels.keys(), labels
                    assert labels['更换图片']['width'] == labels['更换图片']['height'] == 72, labels
                    window.click('默认头像（不用图片）')
                    labels = window.labels()
                    assert '选择图片' in labels and '移除图片' not in labels, labels
                window.click('返回')
                assert {'用户', '提供商'} <= window.labels().keys()
            window.click('返回')
            assert '给 Core 的消息' in window.labels()
            assert config.read_bytes() == initial
            print('Compact settings: Shard navigation and persisted preferences restored')
        finally:
            window.close()

        with closing(sqlite3.connect(Path(data, 'dl.sqlite'))) as db:
            mode = db.execute('SELECT theme_mode FROM frontend_settings WHERE singleton = 1').fetchone()
            assert db.execute('SELECT display_name, avatar_png, avatar_preset FROM user_profile').fetchone() == ('林悦', None, None)
        assert mode == ('system',), mode


if __name__ == '__main__':
    if len(sys.argv) == 2:
        native_flow.BIN = Path(sys.argv[1]).resolve()
    run()
