"""Offline wire checks for group-scoped deletion, aliases and channel precedence."""
import http.client
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer
from verify_anthropic_adaptive_thinking import Upstream
from verify_dispatch_timing import free_port


def main(binary):
    sonnet, haiku, opus = 'claude-sonnet-5-6', 'claude-haiku-5-5', 'claude-opus-5-6'
    peer = ThreadingHTTPServer(('127.0.0.1', 0), Upstream)
    peer.hits = []
    threading.Thread(target=peer.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        cfg = {'providers': [{'provider': 'shared', 'engine': 'claude',
                'base_url': f'http://127.0.0.1:{peer.server_port}/v1/messages',
                'api': 'test', 'model': [sonnet, haiku, opus, 'alias'],
                'preferences': {'omit_opus_56_inferred_disabled_thinking': True,
                                'post_body_parameter_overrides': {sonnet: {'max_tokens': 256}}}}],
               'api_keys': [{'api': 'admin-fixture', 'role': 'admin', 'model': ['all']}] +
               [{'api': k, 'model': ['shared/*']} for k in ('client-one', 'client-two')]}
        (root/'cfg').write_text(json.dumps(cfg))
        port = free_port()
        env = {k: os.environ[k] for k in ('PATH', 'HOME', 'TMPDIR', 'LANG') if k in os.environ}
        env.update(PORT=str(port), DISABLE_DATABASE='true', UNI_API_CONFIG_PATH=str(root/'cfg'),
                   RUST_RESPONSES_CONFIG_SNAPSHOT_PATH=str(root/'snapshot'),
                   UNI_API_SHARED_MEMORY_RESERVATION_PATH=str(root/'ledger'),
                   RUST_REQUEST_SPOOL_DIRECTORY=str(root/'spool'), NO_PROXY='127.0.0.1,localhost',
                   RUST_REQUEST_SPOOL_DISK_RESERVE_BPS='0', RUST_REQUEST_SPOOL_INODE_RESERVE_BPS='0')
        proc = subprocess.Popen([str(binary)], cwd=root, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def call(path, body=None, key='admin-fixture'):
            c = http.client.HTTPConnection('127.0.0.1', port, timeout=8)
            try:
                c.request('GET' if body is None else 'POST', path,
                          None if body is None else json.dumps(body),
                          {'Authorization': 'Bearer '+key, 'Content-Type': 'application/json'})
                r = c.getresponse()
                data = r.read()
                assert r.status == 200, (path, r.status, data[:150])
                return json.loads(data)
            finally:
                c.close()

        try:
            for _ in range(150):
                try:
                    call('/healthz')
                    break
                except OSError:
                    time.sleep(.05)
            path = '/v1/route-groups'
            view = call(path)
            user = view['keys'][1]
            for model, field, condition in [
                (sonnet, 'thinking', {'type': 'disabled'}), (haiku, 'temperature', 0),
                (opus, 'thinking', {'type': 'disabled'}),
            ]:
                view = call(path, {'revision': view['revision'], 'operation_id': model,
                                  'action': 'set_group_access_programs', 'enabled': False,
                                  'id': user['models'][model], 'model': model,
                                  'body_overrides': {'max_tokens': 128, '__remove__': [{'path': field, 'where': condition}]}})
            call(path, {'revision': view['revision'], 'operation_id': 'alias',
                        'action': 'assign', 'id': user['id'], 'model': 'alias',
                        'group': user['models'][sonnet], 'group_model': sonnet})

            def wire(model, key='client-one', endpoint='/v1/messages', **kwargs):
                peer.hits.clear()
                call(endpoint, {'model': model, 'messages': [{'role': 'user', 'content': 'test'}],
                                'max_tokens': 64, **kwargs}, key)
                assert len(peer.hits) == 1
                return peer.hits[0]

            off = {'type': 'disabled'}
            for endpoint in ['/v1/messages', '/v1/chat/completions']:
                assert 'thinking' not in wire(opus, endpoint=endpoint, thinking=off)
                assert wire(opus, 'client-two', endpoint, thinking=off)['thinking'] == off
                assert wire(opus, endpoint=endpoint, thinking={'type': 'adaptive'})['thinking']['type'] == 'adaptive'
                item = wire(sonnet, endpoint=endpoint, thinking=off, temperature=0)
                assert 'thinking' not in item and item['temperature'] == 0 and item['max_tokens'] == 256
                for number in [0, 0.0]:
                    item = wire(haiku, endpoint=endpoint, temperature=number, thinking=off)
                    assert 'temperature' not in item and item['thinking'] == off and item['max_tokens'] == 128
            assert wire(sonnet, thinking={'type': 'adaptive'})['thinking']['type'] == 'adaptive'
            assert 'thinking' not in wire('alias', thinking=off)
            assert wire(sonnet, key='client-two', thinking=off)['thinking'] == off
            print('PASS group filtering on Messages and converted Chat, alias and caller isolation')
        finally:
            proc.terminate()
            proc.wait(timeout=10)
            peer.shutdown()
            peer.server_close()


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve())
