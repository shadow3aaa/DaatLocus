"""Run against the markdown_render example built with --features headless.

Requires Pillow. The fixture never opens a native window or fetches an asset.
"""
import json
from itertools import groupby
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from PIL import Image, ImageChops


def walk(node):
    yield node
    for child in node['children']:
        yield from walk(child)


def semantics(node, key):
    return (node.get('accessibility') or {}).get(key)


def label(node):
    return semantics(node, 'label') or semantics(node, 'value') or ''


def find(nodes, value, role=None):
    return next(n for n in nodes if value in label(n) and n['bounds']
                and (role is None or semantics(n, 'role') == role))


def crop(image, node):
    b = node['bounds']
    x, y, w, h = (round(b[k]) for k in ('x', 'y', 'width', 'height'))
    assert w > 0 and h > 0, b
    assert x >= 0 and y >= 0 and x + w <= image.width and y + h <= image.height, b
    return image.crop((x, y, x + w, y + h))


def ink_count(area, background):
    return sum(max(pixel) > 20 for pixel in ImageChops.difference(
        area, Image.new('RGB', area.size, background)).getdata())


def tile_pixels(image, tile):
    pixels = crop(image, tile)
    assert pixels.size == (48, 24), pixels.size
    count = sum(r > 240 and g < 20 and b > 240 for r, g, b in pixels.getdata())
    assert count > 900, count


def ink_mask(area):
    mask = ImageChops.difference(area, Image.new('RGB', area.size, area.getpixel((0, 0))))
    return mask.convert('L').point(lambda value: 255 if value > 40 else 0)


def bands(length, has_ink):
    return [(values[0], values[-1] + 1) for ink, group in groupby(range(length), has_ink)
            if ink and (values := list(group))]


def ink_rows(mask):
    return bands(mask.height, lambda y: mask.crop((0, y, mask.width, y + 1)).getbbox() is not None)


def check_anchors(call, snapshot):
    def click(node):
        b = node['bounds']
        assert b['width'] > 0 and b['height'] > 0, b
        for kind in ('move', 'press', 'release'):
            call('input', kind=kind, x=b['x'] + b['width'] / 2,
                 y=b['y'] + b['height'] / 2, button='left')
            call('render', frames=2)

    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        call('render', frames=2)
        nodes = snapshot()
        if any(label(n) == 'Unbased relative' for n in nodes) and any(
                label(n) == 'Jump to result' and semantics(n, 'role') == 'Link' for n in nodes):
            break
    else:
        raise AssertionError([(label(n), semantics(n, 'role')) for n in nodes if label(n)])

    def heading(title):
        return find(snapshot(), title, 'Heading')

    def host_calls(expected):
        assert label(find(snapshot(), 'Host calls:')) == expected

    def inert(value):
        nodes = snapshot()
        find(nodes, value)
        assert not any(value in label(n) and semantics(n, 'role') == 'Link' for n in nodes)

    for value in ('Missing target', 'Network path', 'Unbased relative'):
        inert(value)
    host_calls('Host calls: 0 ')
    viewport_top = heading('Native anchor fixture')['bounds']['y']
    assert viewport_top > 0, viewport_top
    before = heading('Result section')['bounds']['y']
    assert before > viewport_top + 300, before
    click(find(snapshot(), 'Jump to result', 'Link'))
    result = heading('Result section')
    assert abs(result['bounds']['y'] - viewport_top) <= 1, result['bounds']
    host_calls('Host calls: 0 ')
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'anchor.png')
        call('render', frames=2, out=path)
        image = Image.open(path).convert('RGB')
        area = crop(image, result)
        assert ink_count(area, area.getpixel((0, 0))) > 30
    click(find(snapshot(), 'Read relative report', 'Link'))
    expected = 'Host calls: 1 https://docs.invalid/project/report.html?mode=full#summary'
    host_calls(expected)
    assert heading('Result section')['bounds'] == result['bounds']
    click(find(snapshot(), 'Jump to explicit target', 'Link'))
    explicit = heading('Explicit target')['bounds']['y']
    assert abs(explicit - viewport_top) <= 1, explicit
    click(find(snapshot(), 'Back to top', 'Link'))
    assert heading('Native anchor fixture')['bounds']['y'] == viewport_top
    host_calls(expected)
    print(f'Native anchor viewport: heading moved from y={before} to y={result["bounds"]["y"]} with visible ink; '
          f'explicit Unicode heading ID reached y={explicit}; # returned to top; relative link delivered once without scrolling')


def check_blocks(call, snapshot):
    fence = 'let FENCE = "east";\n    let FENCE = "east";\n\n' + 'H' * 50 + '\n$x^2$\n'
    indent = 'INDENT\n    INDENT\n\n' + 'M' * 50 + '\nEND\n'
    metrics = []
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'blocks.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if sum(semantics(n, 'role') == 'Code' for n in nodes) == 2:
                    break
            else:
                raise AssertionError([(label(n), semantics(n, 'role')) for n in nodes if label(n)])
            image = Image.open(path).convert('RGB')
            assert not any(semantics(n, 'role') == 'Image' for n in nodes), 'code rendered as math'
            buttons = [n for n in nodes if semantics(n, 'role') == 'Button']
            assert [label(n) for n in buttons] == ['Copy code', 'Copy code']
            assert all(semantics(n, 'focusable') for n in buttons)
            code_metrics = []
            for (source, token, language), button in zip(
                    ((fence, 'FENCE', 'rust'), (indent, 'INDENT', 'text')), buttons):
                code = find(nodes, token, 'Code')
                assert label(code) == source, repr(label(code))
                title = next(n['bounds'] for n in nodes if label(n) == language)
                target = button['bounds']
                assert target['width'] == target['height'] == 32, target
                area = crop(image, code)
                x, y = (code['bounds'][key] for key in ('x', 'y'))
                inset = 16
                header_top = y - inset - 48
                icon_in_target = (target['height'] - 16) / 2
                assert title['x'] == x and title['height'] == 16, (title, code['bounds'])
                assert title['y'] - header_top == target['y'] + icon_in_target - header_top == inset
                assert width - 16 - (target['x'] + target['width'] - icon_in_target) == inset
                # The native focus ring extends 5px beyond the target.
                assert target['y'] - header_top == width - 16 - target['x'] - target['width'] == 8
                assert y - inset - (target['y'] + target['height']) == 8
                # Check actual inner padding: the fill extends past the text
                # on both the top and left, rather than starting at its bounds.
                fill = area.getpixel((0, 0))
                pixels = area.getdata()
                keyword = sum(r - g > 40 and b - g > 40 for r, g, b in pixels)
                string = sum(g - r > 30 and g - b > 20 for r, g, b in pixels)
                if token == 'FENCE':
                    assert min(keyword, string) >= 10, (keyword, string)
                else:
                    assert keyword == string == 0, (keyword, string)
                assert fill == image.getpixel((x - 4, y)) == image.getpixel((x, y - 4))
                assert fill != image.getpixel((x - 16, y))
                header_y = round(target['y'] + target['height'] / 2)
                assert image.getpixel((x - 4, header_y)) != fill, 'header must have its own fill'
                edge = image.getpixel((x - inset, header_y))
                assert edge == image.getpixel((x - inset, y)) and edge != fill, 'one continuous outline'
                mask = ink_mask(area)
                rows = ink_rows(mask)
                assert len(rows) == (4 if width == 640 else 5), (token, rows)
                boxes = [mask.crop((0, top, mask.width, bottom)).getbbox()
                         for top, bottom in rows]
                delta = boxes[1][0] - boxes[0][0]
                assert 20 <= delta <= 50, (token, delta, boxes)
                assert abs((boxes[1][2] - boxes[0][2]) - delta) <= 1, boxes
                # The deliberately empty source line has no ink and occupies one line.
                step = rows[1][0] - rows[0][0]
                assert step > 0 and abs(rows[2][0] - rows[1][0] - 2 * step) <= 2, rows
                # Wrapping is visual only. Measure the combined widths of the repeated
                # glyph line across its segments to catch clipping/dropped characters.
                span = sum(box[2] - box[0] for box in boxes[2:-1])
                assert all(box[0] <= 2 for box in boxes[2:]), boxes
                code_metrics.append((delta, span, len(rows), code['bounds']['height']))

            quotes = [n for n in nodes if semantics(n, 'role') == 'Blockquote']
            assert len(quotes) == 2
            outer, inner = quotes
            assert any(n is inner for n in walk(outer))
            top = find(list(walk(outer)), 'Outer quote text.', 'Paragraph')
            nested = find(list(walk(inner)), 'Inner quote text wraps', 'Paragraph')
            bottom = find(list(walk(outer)), 'Outer quote resumes.', 'Paragraph')
            assert not any(n is bottom for n in walk(inner))
            before = find(nodes, 'Plain text before the blocks.', 'Paragraph')['bounds']
            after = find(nodes, 'Plain text after the blocks.', 'Paragraph')['bounds']
            a, b, c = (n['bounds'] for n in (top, nested, bottom))
            assert before['x'] == after['x'] < a['x'] == c['x'] < b['x'], (before, a, b, c, after)
            assert a['y'] + a['height'] <= b['y'] < b['y'] + b['height'] <= c['y'] < after['y']
            quote_rows = [len(ink_rows(ink_mask(crop(image, node))))
                          for node in (top, nested, bottom)]
            assert quote_rows == ([1, 1, 1] if width == 640 else [1, 3, 1]), quote_rows
            # Both quotes draw a left rail, with no fill or right-side border.
            y = b['y'] + b['height'] // 2
            background = image.getpixel((before['x'] - 1, y))
            rail = image.getpixel((before['x'] + 1, y))
            assert rail != background
            for quote, text_node in ((outer, top), (inner, nested)):
                x, w = (quote['bounds'][key] for key in ('x', 'width'))
                end = text_node['bounds']['x']
                gutter = [image.getpixel((i, y)) for i in range(x, end)]
                assert gutter == [rail] * 3 + [background] * (end - x - 3), gutter
                assert image.getpixel((x + w - 1, y)) == background
            metrics.append((code_metrics, b['height']))
            print(f'{width}px native blocks: fenced/indented code {code_metrics[0][2]}/{code_metrics[1][2]} ink rows, '
                   f'four-space offsets {code_metrics[0][0]}/{code_metrics[1][0]}px; '
                   f'quote text x={a["x"]}/{b["x"]}/{c["x"]}, {quote_rows[1]} inner ink row(s) ({b["height"]}px)')
            for source, button in zip((fence, indent), buttons):
                b = button['bounds']
                for kind in ('move', 'press', 'release'):
                    call('input', kind=kind, x=b['x'] + b['width'] / 2,
                         y=b['y'] + b['height'] / 2, button='left')
                    call('render', frames=2)
                expected = f'Copied: {json.dumps(source)}'
                assert any(label(n) == expected for n in snapshot()), expected
            print(f'{width}px code headers: language, outline, and copy of the exact block body')
    (wide, wide_quote), (narrow, narrow_quote) = metrics
    assert narrow_quote > wide_quote, metrics
    for (wide_indent, wide_span, _, wide_h), (narrow_indent, narrow_span, _, narrow_h) in zip(wide, narrow):
        assert wide_indent == narrow_indent and abs(wide_span - narrow_span) <= 4, metrics
        assert narrow_h > wide_h, metrics


def check_lists(call, snapshot):
    def direct_items(root):
        for child in root['children']:
            role = semantics(child, 'role')
            if role == 'ListItem':
                yield child
            elif role != 'List':
                yield from direct_items(child)

    def gap(above, below):
        a, b = above['bounds'], below['bounds']
        return b['y'] - a['y'] - a['height']

    widths = (640, 345)
    line_counts = []
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'lists.png')
        for width in widths:
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                lists = [n for n in nodes if semantics(n, 'role') == 'List']
                if len(lists) == 4:
                    break
            else:
                raise AssertionError([(label(n), semantics(n, 'role')) for n in nodes if label(n)])
            image = Image.open(path).convert('RGB')
            tight, loose, outer, inner = lists
            assert any(n is inner for n in walk(outer))
            t0, t1 = direct_items(tight)
            l0, l1 = direct_items(loose)
            o0, o1 = direct_items(outer)
            i0, i1 = direct_items(inner)
            for item, marker in ((t0, '3.'), (t1, '4.'), (l0, '3.'), (l1, '4.'), (i0, '•')):
                assert ink_mask(crop(image, find(list(walk(item)), marker, 'Label'))).getbbox()
            t = find(list(walk(t0)), 'Tight first item', 'Paragraph')
            l = find(list(walk(l0)), 'Loose first item', 'Paragraph')
            second = find(list(walk(l0)), 'Loose second paragraph.', 'Paragraph')
            last = find(list(walk(l1)), 'Loose last item.', 'Paragraph')
            assert t['bounds']['x'] == l['bounds']['x'] == second['bounds']['x'] == last['bounds']['x']
            assert l['bounds']['x'] > l0['bounds']['x']
            item_gaps = [gap(t0, t1), gap(l0, l1), gap(o0, o1), gap(i0, i1)]
            assert item_gaps == [0, 10, 0, 10], item_gaps
            paragraph_gap = gap(l, second)
            assert paragraph_gap == 10 and gap(second, last) == 10
            blank = image.crop((l['bounds']['x'], l['bounds']['y'] + l['bounds']['height'],
                                width - 16, second['bounds']['y']))
            assert ink_mask(blank).getbbox() is None
            counts = []
            for paragraph in (t, l):
                mask = ink_mask(crop(image, paragraph))
                rows = ink_rows(mask)
                assert rows
                starts = [mask.crop((0, y, mask.width, end)).getbbox()[0] for y, end in rows]
                assert max(starts) <= 3, starts  # continuation lines share the item indent
                counts.append(len(rows))
            assert ink_mask(crop(image, second)).getbbox()
            line_counts.append(counts)
            print(f'{width}px native lists: item gaps tight/loose {item_gaps[0]}/{item_gaps[1]}px; '
                  f'loose paragraph gap {paragraph_gap}px; first items {counts[0]}/{counts[1]} ink rows; '
                  f'nested outer/inner gaps {item_gaps[2]}/{item_gaps[3]}px')
    assert line_counts == [[1, 1], [2, 2]], line_counts


def check_breaks(call, snapshot):
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'breaks.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'Hard tile' and semantics(n, 'role') == 'Image' for n in nodes):
                    break
            else:
                raise AssertionError([(label(n), semantics(n, 'role')) for n in nodes if label(n)])
            image = Image.open(path).convert('RGB')
            plain_soft, plain_hard, mixed_soft, mixed_hard = (
                n for n in nodes if semantics(n, 'role') == 'Paragraph'
            )
            assert label(plain_soft) == 'TextSoft followed by several words SoftTailWord'
            assert label(plain_hard) == 'TextHardFirst\nTextHardSecond\nTextHardLast'

            def mask(node):
                area = crop(image, node)
                fill = image.getpixel((0, node['bounds']['y']))
                return ImageChops.difference(area, Image.new('RGB', area.size, fill)).convert('L').point(
                    lambda value: 255 if value > 40 else 0)

            counts = [len(ink_rows(mask(p))) for p in (plain_soft, plain_hard, mixed_soft, mixed_hard)]
            assert counts == ([1, 3, 1, 3] if width == 640 else [2, 3, 2, 3]), counts
            for p in (plain_soft, plain_hard):
                bitmap = mask(p)
                rows = ink_rows(bitmap)
                pitch, remainder = divmod(bitmap.height, len(rows))
                assert remainder == 0
                for i, (top, end) in enumerate(rows):
                    assert i * pitch <= top < end <= (i + 1) * pitch, (pitch, rows)
                    assert bitmap.crop((0, top, bitmap.width, end)).getbbox()[0] <= 2
            soft_nodes, hard_nodes = list(walk(mixed_soft)), list(walk(mixed_hard))
            soft = find(soft_nodes, 'Soft tile', 'Image')
            hard = find(hard_nodes, 'Hard tile', 'Image')
            for tile, size in ((soft, (312, 24)), (hard, (48, 12))):
                area = crop(image, tile)
                assert area.size == size, area.size
                assert all(r > 240 and g < 20 and b > 240 for r, g, b in area.getdata())

            s = soft['bounds']
            tail = find(soft_nodes, 'MixedSoftTail', 'Label')['bounds']
            if width == 640:
                assert s['x'] + s['width'] < tail['x'] and s['y'] == tail['y'], (s, tail)
            else:
                assert tail['y'] == s['y'] + s['height'] and tail['x'] == s['x'], (s, tail)

            first, second, last = (find(hard_nodes, label, 'Label')['bounds'] for label in
                                   ('MixedHardFirst', 'MixedHardSecond', 'MixedHardLast'))
            assert first['x'] == second['x'] == last['x']
            assert first['y'] <= hard['bounds']['y'] < second['y']
            assert first['y'] + first['height'] == second['y']
            assert second['y'] + second['height'] == last['y']
            print(f'{width}px native breaks: soft text/mixed {counts[0]}/{counts[2]} rows; '
                  f'hard text/mixed {counts[1]}/{counts[3]} rows; image pixels and line origins OK')


def check_rules(call, snapshot):
    pairs = (
        ('Before hyphen rule.', 'Between hyphen and star rules.'),
        ('Between hyphen and star rules.', 'Between star and underscore rules.'),
        ('Between star and underscore rules.', 'After underscore rule.'),
    )

    def check_stroke(image, above, below, left, right, expected_gap):
        a, b = above['bounds'], below['bounds']
        start, stop = a['y'] + a['height'], b['y']
        # Compare every gap row to the first, including a pixel outside each end.
        # This isolates the stroke from the surrounding background.
        band = image.crop((left - 1, start, right + 1, stop))
        assert band.height >= 3, (a, b)
        background = band.crop((0, 0, band.width, 1))
        changes = [
            (y, diff)
            for y in range(band.height)
            if (diff := ImageChops.difference(
                background, band.crop((0, y, band.width, y + 1))).getbbox())
        ]
        span = right - left
        assert changes == [(expected_gap, (1, 0, span + 1, 1))], changes
        assert stop - start - changes[0][0] - 1 == expected_gap, (a, b, changes)
        return span

    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'rules.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'After quoted rule.' and semantics(n, 'role') == 'Paragraph'
                       for n in nodes):
                    break
            else:
                raise AssertionError('thematic break fixture did not mount')
            image = Image.open(path).convert('RGB')
            for before, after in pairs:
                span = check_stroke(image, find(nodes, before, 'Paragraph'),
                                    find(nodes, after, 'Paragraph'), 16, width - 16, 10)
            quote, = (n for n in nodes if semantics(n, 'role') == 'Blockquote')
            quoted = list(walk(quote))
            bounds = quote['bounds']
            quoted_span = check_stroke(image, find(quoted, 'Before quoted rule.', 'Paragraph'),
                                       find(quoted, 'After quoted rule.', 'Paragraph'),
                                       bounds['x'] + 12, bounds['x'] + bounds['width'] - 12, 8)
            print(f'{width}px native thematic breaks: three {span}x1px strokes with 10px gaps; '
                  f'quoted {quoted_span}x1px stroke with 8px gaps')


def check_script_objects(call, snapshot):
    def parent_with(nodes, target):
        return next(n for n in nodes if semantics(n, 'role') == 'Paragraph'
                    and any(m is target for m in walk(n)))

    def bottom(node):
        return round(node['bounds']['y']) + round(node['bounds']['height'])

    def ink_bottom(image, node):
        area = crop(image, node)
        y = round(node['bounds']['y'])
        fill = image.getpixel((0, y))
        mask = ImageChops.difference(area, Image.new('RGB', area.size, fill)).convert('L')
        box = mask.point(lambda value: 255 if value > 40 else 0).getbbox()
        assert box is not None, (label(node), node['bounds'])
        return y + box[3], box[3] - box[1]

    def tile(image, node, expected):
        area = crop(image, node)
        assert area.size == expected, (label(node), area.size, expected)
        assert all(r > 240 and g < 20 and b > 240 for r, g, b in area.getdata())
        return bottom(node)

    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'script-objects.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'Text after the wide script.' for n in nodes):
                    break
            else:
                raise AssertionError('script object fixture did not mount')
            image = Image.open(path).convert('RGB')

            base, raised, lowered = (find(nodes, value, 'Image') for value in
                                     ('Base tile', 'Raised tile', 'Lowered tile'))
            base_y = tile(image, base, (30, 20))
            raised_y = tile(image, raised, (21, 14))
            lowered_y = tile(image, lowered, (21, 14))
            assert abs((base_y - raised_y) - 6) <= 1, (base_y, raised_y)
            assert abs((lowered_y - base_y) - 4) <= 1, (base_y, lowered_y)
            text_inks = [ink_bottom(image, n)[0] for n in walk(parent_with(nodes, base))
                         if semantics(n, 'role') == 'Label' and label(n) == 'H']
            assert len(text_inks) == 4 and all(abs(y - base_y) <= 1 for y in text_inks), text_inks

            formulas = [n for n in nodes if semantics(n, 'role') == 'Image'
                        and label(n) not in ('Base tile', 'Raised tile', 'Lowered tile', 'Wrap tile', 'Wide script')]
            assert len(formulas) == 5, [(label(n), n['bounds']) for n in formulas]
            *formulas, wrap_math = formulas
            assert len({label(n) for n in formulas}) == 1  # speech kept at all script depths
            base_ink, sup, sub, nested = (ink_bottom(image, n) for n in formulas)
            assert abs((base_ink[0] - sup[0]) - 6) <= 2, (base_ink, sup)
            assert abs((sub[0] - base_ink[0]) - 4) <= 2, (base_ink, sub)
            assert 0 < base_ink[0] - nested[0] < base_ink[0] - sup[0], (base_ink, sup, nested)
            assert 0 < nested[1] < sup[1] == sub[1] < base_ink[1], (base_ink, sup, sub, nested)
            plain = [ink_bottom(image, n)[0] for n in walk(parent_with(nodes, formulas[0]))
                     if semantics(n, 'role') == 'Label' and label(n) == 'H']
            assert len(plain) == 5 and all(abs(y - base_ink[0]) <= 2 for y in plain), plain

            wrap_tile = find(nodes, 'Wrap tile', 'Image')
            for wrap, wrap_y in ((wrap_tile, tile(image, wrap_tile, (69, 14))),
                                 (wrap_math, ink_bottom(image, wrap_math)[0])):
                wrap_nodes = list(walk(parent_with(nodes, wrap)))
                prefix = find(wrap_nodes, 'WWWWWWWWWWWWWWWWW', 'Label')
                suffix = find(wrap_nodes, 'H', 'Label')
                assert abs(ink_bottom(image, suffix)[0] - wrap_y - 6) <= 1
                if width == 640:
                    assert wrap['bounds']['x'] > prefix['bounds']['x'] and wrap['bounds']['y'] < bottom(prefix)
                else:
                    assert wrap['bounds']['x'] == prefix['bounds']['x'] and wrap['bounds']['y'] >= bottom(prefix)

            wide = find(nodes, 'Wide script', 'Image')
            tile(image, wide, (432, 43) if width == 640 else (313, 31))
            w = wide['bounds']
            fill = image.getpixel((0, round(w['y'])))
            right_gutter = image.crop((round(w['x'] + w['width']), round(w['y']), width, bottom(wide)))
            assert ImageChops.difference(right_gutter, Image.new('RGB', right_gutter.size, fill)).getbbox() is None
            assert bottom(wide) < find(nodes, 'Text after the wide script.', 'Paragraph')['bounds']['y']
            print(f'{width}px script objects: image +{base_y-raised_y}/-{lowered_y-base_y}px, '
                  f'math +{base_ink[0]-sup[0]}/-{sub[0]-base_ink[0]}px, '
                  f'nested math +{base_ink[0]-nested[0]}px; wide tile {w["width"]}x{w["height"]}px')


def check_inline_styles(call, snapshot):
    def columns(mask):
        return bands(mask.width, lambda x: mask.crop((x, 0, x + 1, mask.height)).getbbox() is not None)

    def ink_row(mask, row):
        top, bottom = row
        return mask.crop((0, top, mask.width, bottom))

    def lean(mask):
        top, bottom = ink_rows(mask)[0]
        edges = [mask.crop((0, y, mask.width, y + 1)).getbbox()[0]
                 for y in (top, bottom - 1)]
        return edges[0] - edges[1]

    code_label = ' AA  BB CC $x^2$ '
    prefix = 'W' * 17 + ' '
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'inline-styles.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'End of inline styles.' for n in nodes):
                    break
            else:
                raise AssertionError('inline styles fixture did not mount')
            image = Image.open(path).convert('RGB')
            mask = lambda n: ink_mask(crop(image, n))
            paragraphs = [n for n in nodes if semantics(n, 'role') == 'Paragraph']
            normal_i, mono_i = (mask(n) for n in paragraphs if label(n) == 'iiiiii')
            normal_w, mono_w = (mask(n) for n in paragraphs if label(n) == 'WWWWWW')
            assert all(m.getbbox() for m in (normal_i, normal_w, mono_i, mono_w))
            assert normal_w.width > 2 * normal_i.width
            assert mono_i.width == mono_w.width
            assert len(columns(mono_i)) == 6  # adjacent W strokes can touch

            roman, italic, bold, bold_italic = (mask(n) for n in paragraphs if label(n) == 'HHHH')
            assert all(len(ink_rows(m)) == 1 for m in (roman, italic, bold, bold_italic))
            slants = [lean(m) for m in (roman, italic, bold, bold_italic)]
            counts = [m.histogram()[255] for m in (roman, italic, bold, bold_italic)]
            assert abs(slants[0]) <= 1 and abs(slants[2]) <= 1 and min(slants[1], slants[3]) >= 2, slants
            assert counts[2] > counts[0] * 1.2 and counts[3] > counts[1] * 1.2, counts

            code, = (n for n in paragraphs if label(n) == code_label)
            tile, = (n for n in nodes if semantics(n, 'role') == 'Image')
            assert label(tile) == 'Inline style tile'  # the dollar expression produced no math image
            mixed = next(n for n in paragraphs if any(child is tile for child in walk(n)))
            parts = [n for n in walk(mixed) if semantics(n, 'role') == 'Label']
            assert ''.join(label(n) for n in parts) == code_label, [label(n) for n in parts]
            origin = parts[0]['bounds']['x']
            assert origin > tile['bounds']['x'] + tile['bounds']['width']
            code_mask = mask(code)
            # Compare all columns to the text-only rendering, including leading,
            # repeated internal and trailing monospace spaces. Each flow piece
            # rounds its width to a pixel, so allow cumulative subpixel error.
            mixed_cols = []
            def relative_x(node):
                return round(node['bounds']['x'] - origin)

            for n in parts:
                m = mask(n)
                assert len(ink_rows(m)) == 1 and m.height == code_mask.height
                mixed_cols.extend(relative_x(n) + x for x, _ in columns(m))
            plain_cols = [x for x, _ in columns(code_mask)]
            assert len(plain_cols) == len(mixed_cols) == 11, (plain_cols, mixed_cols)
            assert max(abs(a - b) for a, b in zip(plain_cols, mixed_cols)) <= 4, (plain_cols, mixed_cols)
            assert abs(relative_x(parts[-1]) + parts[-1]['bounds']['width'] - code_mask.width) <= 4

            wrapped_code = mask(find(paragraphs, prefix + 'TTTT  $x^2$', 'Paragraph'))
            wrapped_strong = mask(find(paragraphs, prefix + 'HHHHHHHH', 'Paragraph'))
            for sample in (wrapped_code, wrapped_strong):
                assert len(ink_rows(sample)) == (1 if width == 640 else 2), ink_rows(sample)
            if width == 345:
                tex = ink_row(wrapped_code, ink_rows(wrapped_code)[-1])
                strong = ink_row(wrapped_strong, ink_rows(wrapped_strong)[-1])
                assert len(columns(tex)) == 5 and columns(tex)[0][0] <= 2
                assert lean(strong) >= 2 and strong.getbbox()[0] <= 2
                assert abs(strong.histogram()[255] - 2 * counts[3]) < counts[3] * .15
            print(f'{width}px inline styles: i/W advances over six glyphs '
                  f'{normal_i.width}/{normal_w.width}px proportional, {mono_i.width}/{mono_w.width}px code; '
                  f'italic/bold-italic slopes {slants[1]}/{slants[3]}px; normal/bold ink {counts[0]}/{counts[2]}px; '
                  f'code spaces and literal TeX match with image; wrapping {len(ink_rows(wrapped_code))} line(s)')


def check_bidi(call, snapshot):
    def paragraph_containing(nodes, value):
        return next(
            node for node in nodes
            if semantics(node, 'role') == 'Paragraph'
            and any(value in label(child) for child in walk(node))
            and node['bounds']
        )

    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'bidi.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'English לפני Arabic مرحبا after אבג.' for n in nodes):
                    break
            else:
                raise AssertionError('bidi fixture did not mount')
            image = Image.open(path).convert('RGB')
            paragraphs = [n for n in nodes if semantics(n, 'role') == 'Paragraph']
            first = paragraph_containing(paragraphs, 'אבג')
            second = paragraph_containing(paragraphs, 'שלום')
            third = paragraph_containing(paragraphs, 'English לפני')
            for node in (first, second, third):
                mask = ink_mask(crop(image, node))
                assert mask.getbbox() and len(ink_rows(mask)) == 1, label(node)
            tile = find(list(walk(first)), 'Bidi tile', 'Image')
            tile_y = tile['bounds']['y']
            formula = next(n for n in walk(first) if semantics(n, 'role') == 'Image' and label(n) != 'Bidi tile')
            assert formula['bounds']['y'] >= tile_y and formula['bounds']['y'] + formula['bounds']['height'] <= tile_y + tile['bounds']['height']
            script_tile = find(list(walk(second)), 'Bidi script tile', 'Image')
            assert script_tile['bounds']['width'] == tile['bounds']['width']
            script_labels = [n for n in walk(second) if semantics(n, 'role') == 'Label']
            assert any(label(n) == 'ABC' for n in script_labels)
            # RTL runs must occupy ink on both sides of the object; a single
            # left-to-right concatenation would leave one side empty.
            area = crop(image, first)
            ink = ink_mask(area)
            mid = area.width // 2
            assert ink.crop((0, 0, mid, area.height)).getbbox()
            assert ink.crop((mid, 0, area.width, area.height)).getbbox()
            print(f'{width}px complex bidi: 3 mixed paragraphs, object/formula baseline delta '
                  f'{abs(tile_y-formula["bounds"]["y"])}px, RTL ink on both sides, '
                  f'line counts {len(ink_rows(ink_mask(crop(image, first))))}/'
                  f'{len(ink_rows(ink_mask(crop(image, third))))}')


def check_math_fallback(call, snapshot):
    def paragraph_containing(nodes, value):
        return next(node for node in nodes
                    if semantics(node, 'role') == 'Paragraph'
                    and (value in label(node) or any(value in label(child) for child in walk(node))))

    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'math-fallback.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) in ('Unsupported: $\\noSuchCommand{a}$.', 'Fallback tile') for n in nodes):
                    break
            else:
                raise AssertionError('math fallback fixture did not mount')
            image = Image.open(path).convert('RGB')
            supported = paragraph_containing(nodes, 'Supported:')
            unsupported = find(nodes, r'Unsupported: $\noSuchCommand{a}$.', 'Paragraph')
            beside = paragraph_containing(nodes, 'Unsupported')
            assert not any(semantics(n, 'role') == 'Image' and label(n) == '1 over 2'
                           for n in walk(supported))
            assert any(label(n) == 'x squared' or label(n) == 'x^2' for n in walk(supported)
                       if semantics(n, 'role') == 'Image')
            assert label(unsupported) == r'Unsupported: $\noSuchCommand{a}$.'
            assert not any(semantics(n, 'role') == 'Image' and label(n) == 'x squared'
                           for n in walk(unsupported))
            tile = find(nodes, 'Fallback tile', 'Image')
            fallback = next(n for n in nodes
                            if semantics(n, 'role') == 'Label' and 'unknownmacro' in label(n))
            assert label(fallback).endswith('}$'), label(fallback)
            assert any(semantics(n, 'role') == 'Label' and label(n) == 'end.' for n in nodes)
            area = crop(image, unsupported)
            assert ink_mask(area).getbbox()
            assert image.getpixel((round(tile['bounds']['x']), round(tile['bounds']['y'])))
            print(f'{width}px math fallback: supported vector is an Image, unsupported TeX remains literal, '
                  f'object flow retained beside fallback text')


def check_extensions(call, snapshot):
    with tempfile.TemporaryDirectory() as temp:
        path = str(Path(temp) / 'extensions.png')
        for width in (640, 345):
            call('resize', width=width, height=720)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                call('render', frames=2, out=path)
                nodes = snapshot()
                if any(label(n) == 'Markdown extensions' for n in nodes):
                    break
            else:
                raise AssertionError('extension fixture did not mount')
            image = Image.open(path).convert('RGB')
            labels = [label(n) for n in nodes if label(n)]
            checkboxes = [n for n in nodes if semantics(n, 'role') == 'CheckBox']
            assert len(checkboxes) == 2
            assert {label(n) for n in checkboxes} == {'Pending task', 'Completed task'}
            assert all((n.get('accessibility') or {}).get('focusable') for n in checkboxes)
            assert '•' not in labels, 'task checkbox must replace the list bullet'
            for checkbox in checkboxes:
                text = find(nodes, f'{label(checkbox)} item', 'Paragraph')['bounds']
                control = checkbox['bounds']
                assert text['x'] == control['x'] + control['width'], (text, control)
                assert abs(text['y'] + text['height'] / 2
                           - control['y'] - control['height'] / 2) <= 1, (text, control)
            assert any('Struck text' in value for value in labels), labels
            assert any(value == '[note]' for value in labels), labels
            tables = [n for n in nodes if semantics(n, 'role') == 'Table']
            assert tables, [(semantics(n, 'role'), label(n)) for n in nodes if label(n)]
            table = tables[-1]
            cells = list(walk(table))
            assert any(semantics(n, 'role') == 'ColumnHeader' and label(n) == 'Name' for n in cells)
            assert any(semantics(n, 'role') == 'ColumnHeader' and label(n) == 'Value' for n in cells)
            assert any(label(n) == '345' for n in cells)
            body = crop(image, table)
            assert ink_mask(body).getbbox()
            print(f'{width}px extensions: task markers, strike, Markdown table roles/ink, and footnote text visible')


def check_extensions_scroll(call, snapshot):
    def center(node):
        b = node['bounds']
        return b['x'] + b['width'] / 2, b['y'] + b['height'] / 2

    def click(node):
        x, y = center(node)
        for kind in ('move', 'press', 'release'):
            call('input', kind=kind, x=x, y=y, button='left')
            call('render', frames=2)

    call('resize', width=345, height=720)
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        call('render', frames=2)
        nodes = snapshot()
        if any(label(n) == '[note]' for n in nodes):
            break
    else:
        raise AssertionError('scroll extension fixture did not mount')
    pending = next(n for n in nodes if semantics(n, 'role') == 'CheckBox' and label(n) == 'Pending task')
    completed = next(n for n in nodes if semantics(n, 'role') == 'CheckBox' and label(n) == 'Completed task')
    click(pending)
    click(completed)
    reference = next(n for n in snapshot() if label(n) == '[note]' and semantics(n, 'role') == 'Link')
    call('render', frames=8)
    before = next(n for n in snapshot() if label(n) == 'Footnote body is far below the reference.')
    top = next(n for n in snapshot() if label(n) == 'Markdown extensions')['bounds']['y']
    assert before['bounds']['y'] > top + 300
    click(reference)
    call('render', frames=20)
    after = next(n for n in snapshot() if label(n) == 'Footnote body is far below the reference.')
    assert 0 <= after['bounds']['y'] < 720, after['bounds']
    back = next(n for n in snapshot() if label(n) == 'Return to reference' and semantics(n, 'role') == 'Link')
    click(back)
    call('render', frames=20)
    restored = next(n for n in snapshot() if label(n) == '[note]')
    assert 0 <= restored['bounds']['y'] < 720
    print('345px extension interaction: both task checkboxes toggled through native actions; footnote jumped to target and returned')


def verify(binary, mode=None):
    env = dict(os.environ, TESSERA_HEADLESS='1', TESSERA_HEADLESS_WIDTH='640',
               TESSERA_HEADLESS_HEIGHT='720', TESSERA_HEADLESS_SCALE_FACTOR='1')
    if mode:
        env['TESSERA_MARKDOWN_FIXTURE'] = mode
    else:
        env.pop('TESSERA_MARKDOWN_FIXTURE', None)
    worker = subprocess.Popen([binary], env=env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, encoding='utf8')

    def read():
        for line in worker.stdout:
            if line.startswith('{'):
                return json.loads(line)
        raise AssertionError(f'headless fixture exited: {worker.poll()}')

    def call(cmd, **kwargs):
        worker.stdin.write(json.dumps({'cmd': cmd, **kwargs}) + '\n')
        worker.stdin.flush()
        result = read()
        assert result['ok'], result
        return result

    def snapshot():
        return list(walk(call('snapshot')['snapshot']['root']))

    def activate(target, url):
        b = target['bounds']
        for kind in ('move', 'press', 'release'):
            call('input', kind=kind, x=b['x'] + b['width'] / 2,
                 y=b['y'] + b['height'] / 2, button='left')
            call('render', frames=2)
        find(snapshot(), f'Link activated: {url}')

    try:
        assert read()['event'] == 'ready'
        if mode:
            {'anchors': check_anchors, 'blocks': check_blocks, 'lists': check_lists,
             'breaks': check_breaks, 'rules': check_rules,
             'script-objects': check_script_objects, 'inline-styles': check_inline_styles,
             'bidi': check_bidi, 'math-fallback': check_math_fallback,
             'extensions': check_extensions, 'extensions-scroll': check_extensions_scroll}[mode](call, snapshot)
            call('shutdown')
            assert worker.wait(timeout=10) == 0
            return
        with tempfile.TemporaryDirectory() as temp:
            path = str(Path(temp) / 'markdown.png')
            for width in (640, 345):
                call('resize', width=width, height=720)
                deadline = time.monotonic() + 15
                while True:
                    call('render', frames=2, out=path)
                    nodes = snapshot()
                    if time.monotonic() > deadline:
                        raise AssertionError([(semantics(n, 'role'), label(n), n['bounds'])
                                              for n in nodes if n.get('accessibility')])
                    try:
                        formula = find(nodes, '1 over 2', 'Image')
                    except StopIteration:
                        continue
                    image = Image.open(path).convert('RGB')
                    ink = ink_count(crop(image, formula), image.getpixel((0, 0)))
                    if ink > 5:
                        break

                assert sum(semantics(n, 'role') == 'List' for n in nodes) == 2
                outer = find(nodes, 'Outer Markdown item')
                inner = find(nodes, 'Inner')
                assert inner['bounds']['x'] > outer['bounds']['x']
                find(nodes, 'mixed')
                for omitted in ('Static HTML heading', 'Nested HTML item', 'Denied source',
                                'NOT RENDERED', '<em>'):
                    assert all(omitted not in label(n) for n in nodes), omitted

                tile = find(nodes, 'Fixture tile', 'Image')
                tile_pixels(image, tile)
                print(f'{width}px: 2 native lists, linked image 48×24, formula {ink} ink pixels; raw HTML omitted')

            activate(find(nodes, 'Fixture tile', 'Link'), 'https://example.com/fixture')
            print('345px: linked image delivered its expected URL')
        call('shutdown')
        assert worker.wait(timeout=10) == 0
    finally:
        if worker.poll() is None:
            worker.kill()
            worker.wait(timeout=10)


if __name__ == '__main__':
    for mode in sys.argv[2:] or ['smoke']:
        verify(sys.argv[1], mode=None if mode == 'smoke' else mode)
