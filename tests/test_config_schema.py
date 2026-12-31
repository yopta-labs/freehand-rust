"""The offline editor schema covers legacy flat and multi-connection profiles."""
import json
from pathlib import Path
import re

from jsonschema import Draft202012Validator

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = json.loads((ROOT / 'config.schema.json').read_text(encoding='utf-8'))


def test_configuration_schema_covers_runtime_connection_keys_and_docs():
    Draft202012Validator.check_schema(SCHEMA)
    validator = Draft202012Validator(SCHEMA)
    config = (ROOT / 'rust/crates/freehand-core/src/config.rs').read_text(encoding='utf-8')
    keys = config.split('pub const CONNECTION_CONFIG_KEYS:', 1)[1].split('];', 1)[0]
    options = SCHEMA['$defs']['connection']['properties'] | SCHEMA['$defs']['modelOptions']['properties']
    assert set(re.findall(r'"([a-z_]+)"', keys)) <= options.keys()
    doc = (ROOT / 'rust/README.md').read_text(encoding='utf-8')
    example = json.loads(doc.split('### Параметры модели и Gateway')[1].split('```json')[1].split('```')[0])
    validator.validate(example)
    validator.validate(dict(active_connection='test', connections={'test': {'config': example}},
                            mcp_servers={'local': {'command': 'example', 'persistent': True}},
                            notify=True, max_cost_usd=0, next_question=False, extension_key=True))


def test_configuration_schema_rejects_malformed_overrides_and_limits():
    validator = Draft202012Validator(SCHEMA)
    local = dict(api_base='http://127.0.0.1:8000/v1')
    validator.validate(dict(gateway=dict(local, model_providers={'*': 'openai-chat', 'one': 'anthropic'})))
    for invalid in [dict(gateway={}), dict(gateway=dict(api_base='http://remote.invalid/v1')),
                    dict(gateway=local, auth='chatgpt'),
                    dict(gateway=dict(local, model_providers={'a*b': 'anthropic'})),
                    dict(gateway=dict(local, model_providers={'a*': 'unknown'})), dict(stream_idle_timeout_ms=0),
                    dict(model_options={'local': {'request_extra': {'tools': []}}}), dict(context_window=-1),
                    dict(shell_environment_policy={'inherit': 'invalid'}), dict(request_max_retries=-1)]:
        assert not validator.is_valid(invalid)
        if 'gateway' in invalid:
            assert not validator.is_valid(dict(connections={'test': {'config': invalid}}))
