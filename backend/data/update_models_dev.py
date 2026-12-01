"""Project a downloaded https://models.dev/api.json into DL's offline snapshot.

Run `python backend/data/update_models_dev.py path/to/api.json` and review the diff.
The source SHA-256 is recorded in the generated file. See models-dev.LICENSE.
"""

import argparse
import hashlib
import json
from pathlib import Path
from urllib.parse import urlsplit

# These bit positions match ModelCapability in src/model_discovery.rs.
INPUT = {'text': 1, 'image': 2, 'audio': 4, 'video': 8}
OUTPUT = {'text': 16, 'image': 32, 'audio': 64, 'embedding': 128, 'embeddings': 128}
TOOLS, REASONING = 256, 512

# Catalog request bases for APIs without a published base, or whose model
# listing lives outside the inference base supplied by models.dev.
CATALOG_BASES = {
    'https://api.openai.com/v1': 'openai',
    'https://api.anthropic.com/v1': 'anthropic',
    'https://generativelanguage.googleapis.com/v1beta/openai': 'google',
    'https://opencode.ai/inference/v1': 'opencode',
    'https://opencode.ai/inference/go/v1': 'opencode-go',
    'https://chatgpt.com/backend-api/codex': 'openai',
}

EFFORT_LEVELS = ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max', 'default')


def reasoning_rows(data):
    for catalog, provider in sorted(data.items()):
        for model in sorted(provider['models'].values(), key=lambda m: m['id']):
            options = model.get('reasoning_options', []) if model.get('reasoning') is True else []
            efforts = {value for option in options if option['type'] == 'effort' for value in option['values']}
            effort_list = ','.join(value for value in EFFORT_LEVELS if value in efforts)
            toggle = any(option['type'] == 'toggle' for option in options)
            budget = next((option for option in options if option['type'] == 'budget_tokens'), None)
            minimum = max(1, budget.get('min', 1)) if budget is not None else 0
            maximum = budget.get('max', 0) if budget is not None else 0
            if effort_list or toggle or budget is not None:
                model_id = model['id']
                if not model_id or not model_id.isprintable():
                    raise ValueError(f'Cannot represent model ID: {model_id!r}')
                yield f'{catalog}\t{model_id}\t{effort_list}\t{int(toggle)}\t{minimum}\t{maximum}'


def project(data):
    def merge(rows, model_id, mask, context, output):
        old_mask, old_context, old_output = rows.get(model_id, (mask, context, output))
        def limit(a, b):
            return min((n for n in (a, b) if n), default=0)
        rows[model_id] = (old_mask & mask, limit(old_context, context), limit(old_output, output))

    shared = {}
    catalogs = {}
    endpoints = {}
    for provider_id, provider in data.items():
        records = catalogs.setdefault(provider_id, {})
        url = urlsplit(provider.get('api') or '')
        if url.scheme in {'http', 'https'} and url.hostname and url.username is None and not url.query and not url.fragment:
            base = f'{url.scheme}://{url.netloc.lower()}{url.path.rstrip("/")}'
            endpoints.setdefault(base, set()).add(provider_id)
        for model in provider['models'].values():
            model_id = model['id']
            if not model_id or model_id.startswith('#') or not model_id.isprintable():
                raise ValueError(f'Cannot represent model ID: {model_id!r}')
            modalities = model.get('modalities', {})
            mask = 0
            for direction, bits in [('input', INPUT), ('output', OUTPUT)]:
                for mode in modalities.get(direction, []):
                    mask |= bits.get(mode, 0)
            if model.get('tool_call') is True:
                mask |= TOOLS
            if model.get('reasoning') is True:
                mask |= REASONING
            context = model.get('limit', {}).get('context', 0)
            context = context if type(context) is int and context > 0 else 0
            output = model.get('limit', {}).get('output', 0)
            output = output if type(output) is int and output > 0 else 0
            merge(records, model_id, mask, context, output)
            if provider_id != 'openai':
                merge(shared, model_id, mask, context, output)
    bases = {base: next(iter(owners)) for base, owners in endpoints.items() if len(owners) == 1}
    bases.update({base: provider for base, provider in CATALOG_BASES.items() if provider in catalogs})
    # Exact OpenAI IDs describe the original model, not a reseller's deployment.
    return catalogs, shared | catalogs.get('openai', {}), bases


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('source', type=Path)
    parser.add_argument('--reasoning-only', action='store_true', help='Refresh the reasoning snapshot independently')
    args = parser.parse_args()
    raw = args.source.read_bytes()
    data = json.loads(raw)
    header = [
        '# Generated from https://models.dev/api.json by update_models_dev.py',
        '# Copyright (c) 2025 models.dev; MIT (models-dev.LICENSE)',
        f'# Source SHA-256: {hashlib.sha256(raw).hexdigest()}',
    ]
    if args.reasoning_only:
        lines = [*header, '# Catalog, exact model ID, effort values, toggle, token min/max (0 = absent)',
                 *reasoning_rows(data)]
        Path(__file__).with_name('models-dev-reasoning.tsv').write_text('\n'.join(lines) + '\n', encoding='utf-8', newline='\n')
        raise SystemExit
    catalogs, models, bases = project(data)
    lines = [
        *header,
        '# B: API base and catalog; S/G: scoped/generic ID, capability mask, context tokens, output tokens',
        *(f'B\t{base}\t{catalog}' for base, catalog in sorted(bases.items())),
        *(f'S\t{catalog}/{model_id}\t{mask:03x}\t{context}\t{output}' for catalog, rows in sorted(catalogs.items())
          for model_id, (mask, context, output) in sorted(rows.items())),
        *(f'G\t{model_id}\t{mask:03x}\t{context}\t{output}' for model_id, (mask, context, output) in sorted(models.items())),
    ]
    Path(__file__).with_name('models-dev.tsv').write_text('\n'.join(lines) + '\n', encoding='utf-8', newline='\n')
