import asyncio
import json
from dataclasses import asdict
from pathlib import Path

import pytest
from observe_fake_engine import answers, function_registered, on_loop, wait_until

from iii import CallAction, InvocationError, current_invocation

CASES = json.loads((Path(__file__).resolve().parents[4] / 'fixtures/fx/invocation-context-cases.json').read_text())
PLAIN, A, B = [case['frame'] for case in CASES['deliveries']]


def publication(engine, name):
    return wait_until(lambda: next((f['publication_id'] for f in engine.frames_of('registerfunction', -1)
                                    if f['id'] == name and 'publication_id' in f), None))


def test_interleaved_deliveries_route_inherited_fx_but_not_ordinary_calls(engine_factory, connect):
    engine = engine_factory([CASES['feature'], 'fx.publication.v1', 'observe.v1', 'local-dispatch.v1'])
    client = connect(engine)
    registration = engine.frames_of('invokefunction')[0]
    assert CASES['feature'] in registration['data']['features']
    seen = []
    ready = asyncio.Event()

    async def entry(label):
        seen.append(label)
        if len(seen) == 2:
            ready.set()
        await asyncio.wait_for(ready.wait(), 3)
        return await client.call_async({'function_id': 'hop1', 'payload': label})

    def hop1(label):
        return client.call({'function_id': 'hop2', 'payload': label})

    def hop2(label):
        public = asdict(current_invocation())
        assert 'fx_context' not in public and public['caller']['function_id'] == 'hop1'
        return client.call({'function_id': 'remote', 'payload': label,
                            'action': CallAction.Void() if label == 'b' else None})

    for name, fn in [('entry', entry), ('hop1', hop1), ('hop2', hop2)]:
        client.register_function(name, fn)
        engine.deliver(dict(function_registered(name, local_dispatch=True), publication_id=publication(engine, name)))
        wait_until(lambda: client._functions[name].observe.confirmed)
    forwarded = set()

    def respond(frame):
        if frame['type'] == 'invokefunction' and frame['function_id'] in {'hop1', 'hop2'}:
            forwarded.add(frame['invocation_id'])
            assert 'publication_id' not in frame
            return [dict(frame, publication_id=publication(engine, frame['function_id']))]
        if frame['type'] == 'invocationresult' and frame['invocation_id'] in forwarded:
            return [frame]
        if frame.get('function_id') == 'remote' and frame.get('invocation_id'):
            return [dict(type='invocationresult', invocation_id=frame['invocation_id'], result=7)]
        return []

    engine.on_frame = respond
    for frame, label in [(A, 'a'), (B, 'b'), (PLAIN, 'plain')]:
        wire = dict(frame, function_id='entry', data=label)
        if 'fx_context' in wire:
            wire['publication_id'] = publication(engine, 'entry')
        if label == 'b':
            wire.pop('invocation_id')
        engine.deliver(wire)
    wait_until(lambda: len([f for f in engine.frames_of('invokefunction') if f['function_id'] == 'remote']) == 3)
    for f in engine.frames_of('invokefunction'):
        if f['function_id'] == 'remote':
            expected = {'a': A, 'b': B, 'plain': PLAIN}[f['data']]
            assert f.get('fx_context') == expected.get('fx_context')
            if 'fx_context' in expected:
                assert json.dumps(f).count(expected['fx_context']) == 1
            else:
                assert 'fx_context' not in f
    for delivery in (A, PLAIN):
        wait_until(lambda: answers(engine, delivery['invocation_id']))
        assert answers(engine, delivery['invocation_id'])[0]['result'] == 7
    routed_hops = {
        (f['function_id'], f['data'], f.get('fx_context'))
        for f in engine.frames_of('invokefunction') if f['function_id'] in {'hop1', 'hop2'}
    }
    assert routed_hops == {(hop, label, delivery['fx_context'])
                           for hop in ('hop1', 'hop2') for label, delivery in [('a', A), ('b', B)]}
    assert all('fx_context' not in f for f in engine.frames_of('invocationresult'))


@pytest.mark.parametrize('mode', ['expired', 'other-client', 'reconnected', 'unnegotiated'])
def test_restricted_continuation_never_downgrades(engine_factory, connect, mode):
    engine = engine_factory([] if mode == 'unnegotiated' else [CASES['feature'], 'fx.publication.v1', 'observe.v1'])
    client = connect(engine)
    other_engine = engine_factory() if mode == 'other-client' else engine
    target = connect(other_engine) if mode == 'other-client' else client
    release = asyncio.Event()
    started, results = [], []

    async def continuation():
        started.append(True)
        await release.wait()
        try:
            await target.call_async({'function_id': 'forbidden', 'payload': {}, 'action': CallAction.Void()})
        except InvocationError as error:
            results.append(error.code)
        else:
            results.append('sent')

    async def handler(_):
        if mode == 'expired':
            asyncio.create_task(continuation())
        else:
            await continuation()

    client.register_function('entry', handler)
    if mode == 'unnegotiated':
        engine.deliver(dict(A, function_id='entry'))
        [reply] = wait_until(lambda: answers(engine, A['invocation_id']))
        assert reply['error']['code'] == 'FX_DENIED' and not started
        return
    identity = publication(engine, 'entry')
    engine.deliver(dict(function_registered('entry'), publication_id=identity))
    engine.deliver(dict(A, function_id='entry', publication_id=identity))
    wait_until(lambda: started)
    if mode == 'expired':
        wait_until(lambda: answers(engine, A['invocation_id']))
    if mode == 'reconnected':
        engine.drop()
        wait_until(lambda: len(engine.sockets) == 2 and client._registered_on_connection)
    on_loop(client, release.set)
    wait_until(lambda: results)
    assert results == ['FX_CONTEXT_UNAVAILABLE']
    assert not any(f.get('function_id') == 'forbidden' for f in other_engine.frames())
