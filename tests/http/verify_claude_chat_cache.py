"""Exercise Claude cache translation and per-attempt policy on loopback."""
import json

from request_contract_fixture import event, gateway

MODEL = 'claude-fable-5-2'
CHAT = '/v1/chat/completions'
KEY = 'claude_chat_auto_cache'
KEYED = {'prompt_cache_key': 'local-session'}
SHORT = {'type': 'ephemeral'}
HOUR = {'type': 'ephemeral', 'ttl': '1h'}


def configure(config):
    for p in config['providers']:
        p['base_url'] = p['base_url'].replace('/v1/responses', '/v1/messages')
        p['model'] = [MODEL, 'other', 'retarget', 'removed']
        p['preferences']['post_body_parameter_overrides'] = {
            'retarget': {'model': MODEL},
            'removed': {'model': MODEL, '__remove__': ['cache_control']},
        }
    config['providers'][1]['preferences'][KEY] = {}


def respond(hit):
    usage = {'input_tokens': 7, 'output_tokens': 1}
    if 'cache_control' in hit['body']:
        usage.update(cache_read_input_tokens=84000, cache_creation_input_tokens=2000)
    message = dict(id='msg_test', type='message', role='assistant', model=hit['case'],
                   content=[{'type': 'text', 'text': 'ok'}], stop_reason='end_turn', usage=usage)
    if not hit['body']['stream']:
        return 200, json.dumps(message).encode(), 'application/json'
    return 200, b''.join([
        event('message_start', message=dict(message, content=[], stop_reason=None)),
        event('content_block_start', index=0, content_block={'type': 'text', 'text': ''}),
        event('content_block_delta', index=0, delta={'type': 'text_delta', 'text': 'ok'}),
        event('content_block_stop', index=0),
        event('message_delta', delta={'stop_reason': 'end_turn'}, usage={'output_tokens': 1}),
        event('message_stop'),
    ]), 'text/event-stream'


with gateway('claude-chat-cache', engine='claude', configure=configure) as (call, peer):
    peer.respond = respond
    auto_ids = set()
    for stream in [False, True]:
        for model, fields, expected in [
            (MODEL, {}, None),
            (MODEL, {**KEYED, 'tools': [{'type': 'function', 'function': {'name': f'f{i}'}}
                                        for i in range(95)]}, SHORT),
            ('other', KEYED, None),
            ('retarget', KEYED, SHORT),
            ('removed', KEYED, None),
            (MODEL, {**KEYED, 'cache_control': HOUR}, HOUR),
            (MODEL, {**KEYED, 'messages': [{'role': 'user', 'content': [
                {'type': 'text', 'text': 'stable', 'cache_control': HOUR}]}]}, None),
        ]:
            result = call(model, CHAT, {'stream': stream, **fields})
            assert result['status'] == 200 and len(result['hits']) == 1, result
            wire = result['hits'][0]['body']
            assert wire.get('cache_control') == expected and 'prompt_cache_key' not in wire, wire
            if 'messages' in fields:
                assert fields['messages'] == wire['messages'], wire
            if 'tools' in fields:
                assert len(wire['tools']) == 95
                auto_ids.add(result['request_id'])
        native = call(MODEL, '/v1/messages', {'stream': stream, 'messages': [
            {'role': 'user', 'content': 'hello'}], 'max_tokens': 16})
        assert native['status'] == 200 and 'cache_control' not in native['hits'][0]['body']

    # The fallback disables automatic writes. It must get an independent body.
    peer.respond = lambda hit: ((503, b'{"error":{"message":"busy"}}', 'application/json')
                                if hit['role'] == 'first' else respond(hit))
    retry = call(MODEL, CHAT, KEYED)
    assert retry['status'] == 200 and [h['body'].get('cache_control') for h in retry['hits']] == [SHORT, None], retry

facts = [f for f in peer.facts if f['kind'] == 'request' and f['request_id'] in auto_ids]
assert len(facts) == 2 and all(f['cache_read_tokens'] == 84000 and f['cache_write_tokens'] == 2000
                               and f['input_tokens'] == 86007 for f in facts), facts
print('PASS Claude Chat cache controls, overrides, retries and usage')
