"""Publication-dependent deliveries use the engine's exact socket-local receipt."""

import asyncio
import io
import json
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID

import pytest
from observe_fake_engine import answers, function_registered, invoke, settle, wait_until
from pydantic import ValidationError

from iii import InvocationError, OutputStream
from iii.iii_types import (
    FunctionRegisteredMessage,
    InvokeFunctionMessage,
    RegisterFunctionMessage,
    RegistrationRejectedMessage,
)

CASE = json.loads((Path(__file__).resolve().parents[4] / 'fixtures/fx/publication-v1.json').read_text())
PUB = CASE['field']
FEATURES = [CASE['feature'], 'fx.function-policy.v1', 'fx.context.v1', 'observe.v1', 'observe.v2']
NAME, EFFECTIVE = CASE['submitted_id'], CASE['effective_id']
# A marked schema: its definition waits for the engine's policy support.
POLICY_SCHEMA = {'request_format': {'type': 'string', 'x-iii-function-ref': True}}


def sent(frame):
    """A shared frame without the key that no SDK sends."""
    return {k: v for k, v in frame.items() if k != 'bound'}


@pytest.mark.parametrize(('model', 'frame'), [
    (RegisterFunctionMessage, CASE['register_a']), (FunctionRegisteredMessage, CASE['accepted_b']),
    (RegistrationRejectedMessage, CASE['rejected_a']), (InvokeFunctionMessage, CASE['deliveries_after_b'][0]['frame']),
    (InvokeFunctionMessage, CASE['ordinary_delivery']),
])
def test_optional_publication_codec(model, frame):
    frame = sent(frame)
    assert model.model_validate(frame).model_dump(by_alias=True, exclude_none=True) == frame
    bare = {k: v for k, v in frame.items() if k != PUB}
    assert model.model_validate(bare).model_dump(by_alias=True, exclude_none=True) == bare
    with pytest.raises(ValidationError):
        model.model_validate({**bare, PUB: 'not-a-uuid'})


def test_prefixed_publications_follow_the_fixture(engine_factory, connect, monkeypatch, caplog):
    engine = engine_factory(FEATURES)
    client = connect(engine)
    seen = []

    def publish(label):
        expected = {**sent(CASE[f'register_{label}']), **POLICY_SCHEMA}
        with monkeypatch.context() as patch:
            patch.setattr('iii.iii.uuid', SimpleNamespace(uuid4=lambda: UUID(expected[PUB])))
            ref = client.register_function(NAME, lambda _: seen.append(label) or label, **POLICY_SCHEMA)
            settle(client, engine)
        assert engine.frames_of('registerfunction')[-1] == expected
        return ref

    hooks = []
    client.on_observation_deliver(NAME, lambda call, observers: hooks.append(call.invocation_id) or call.output)
    old = publish('a')
    ack_b = CASE['accepted_b']
    ack_a = {**ack_b, PUB: CASE['register_a'][PUB]}
    engine.deliver(ack_a)
    settle(client, engine)
    # The fake router retains an already admitted A frame, not a lookup by name.
    stale, fresh, missing = [case['frame'] for case in CASE['deliveries_after_b']]
    old.unregister()
    publish('b')
    engine.deliver(ack_a)
    engine.deliver(CASE['rejected_a'])
    engine.deliver({**ack_b, 'namespace': 'foreign'})
    engine.deliver({k: v for k, v in ack_b.items() if k != PUB})

    def answer(frame):
        engine.deliver(frame)
        return wait_until(lambda: answers(engine, frame['invocation_id']))[-1]

    def deny(frame, tag):
        assert answer({**frame, 'invocation_id': tag})['error']['code'] == 'FX_DENIED'

    deny(fresh, 'before-receipt')
    engine.deliver(ack_b)
    engine.deliver(CASE['rejected_a'])
    assert answer(stale)['error']['code'] == 'FX_DENIED'
    assert answer(missing)['error']['code'] == 'FX_DENIED'
    deny({**fresh, 'function_id': NAME}, 'submitted-is-not-effective')
    deny({**fresh, 'namespace': 'other'}, 'foreign')
    for token in (None, '', {}, 'not-a-uuid'):
        deny({**fresh, PUB: token}, f'malformed-{token}')
    engine.deliver({k: v for k, v in stale.items() if k != 'invocation_id'})
    settle(client, engine)
    assert 'FX_DENIED' in caplog.text and not seen and not hooks
    assert answer(fresh)['result'] == 'b' and seen == ['b']

    def echo(frame):
        if frame.get('function_id') == EFFECTIVE and frame['type'] == 'invokefunction':
            assert PUB not in frame
            return [dict(type='invocationresult', invocation_id=frame['invocation_id'], result=True)]

    engine.on_frame = echo
    assert client.call({'function_id': NAME, 'payload': None, PUB: ack_a[PUB], 'timeout_ms': 500}) is True
    # The current token, including an empty-owner conflict, releases exactly B.
    engine.deliver({**CASE['rejected_a'], PUB: ack_b[PUB]})
    engine.deliver(ack_b)
    deny(fresh, 'revoked')
    with pytest.raises(InvocationError) as refused:
        client.call({'function_id': NAME, 'payload': None, 'timeout_ms': 500})
    assert refused.value.code == 'FUNCTION_NAMESPACE_CONFLICT'
    assert seen == ['b'] and hooks == [fresh['invocation_id']]

    engine.drop()
    wait_until(lambda: len(engine.sockets) == 2 and engine.frames_of('registerfunction', -1))
    replay = engine.frames_of('registerfunction', -1)[-1][PUB]
    assert str(UUID(replay)) == replay and replay not in (ack_a[PUB], ack_b[PUB])
    engine.deliver(ack_b)
    deny(fresh, 'old-socket-token')
    engine.deliver({**ack_b, PUB: replay})
    assert answer({**fresh, PUB: replay, 'invocation_id': 'replayed'})['result'] == 'b'
    assert seen == ['b', 'b']


@pytest.mark.parametrize('missing', ['fx.publication.v1', 'fx.function-policy.v1'])
def test_incompatible_policy_does_not_allocate_pipes_or_disable_plain_calls(engine_factory, connect, missing):
    engine = engine_factory([f for f in FEATURES if f != missing])
    client = connect(engine)
    client.register_function(NAME, lambda _: pytest.fail('unavailable handler'), **POLICY_SCHEMA)
    with pytest.raises(InvocationError) as refused:
        client.call({'function_id': NAME, 'payload': OutputStream.to(io.BytesIO()), 'timeout_ms': 200})
    assert refused.value.code == 'UNSUPPORTED'
    engine.deliver(invoke(NAME, {}, 'bare-policy'))
    assert wait_until(lambda: answers(engine, 'bare-policy'))[0]['error']['code'] == 'FX_DENIED'
    assert not any(f.get('function_id') == 'engine::channels::create' for f in engine.frames())
    plain = CASE['ordinary_delivery']
    client.register_function(plain['function_id'], lambda _: 'plain')
    settle(client, engine)
    registration = engine.frames_of('registerfunction')[-1]
    if missing == CASE['feature']:
        assert registration == {'type': 'registerfunction', 'id': plain['function_id']}
    engine.deliver(plain)
    assert wait_until(lambda: answers(engine, plain['invocation_id']))[0]['result'] == 'plain'


def test_admitted_frame_does_not_switch_handlers_before_task_starts(engine_factory, connect):
    engine = engine_factory(FEATURES)
    client = connect(engine)
    calls = []
    old = client.register_function(NAME, lambda _: calls.append('old'), **POLICY_SCHEMA)
    settle(client, engine)
    token = engine.frames_of('registerfunction')[-1][PUB]
    engine.deliver(dict(function_registered(NAME), publication_id=token))
    settle(client, engine)

    async def replace_in_same_turn():
        await client._handle_message(json.dumps(invoke(NAME, {}, 'admitted', publication_id=token)))
        await client._handle_message(json.dumps(invoke(NAME, {}, 'missing')))
        old.unregister()
        client.register_function(NAME, lambda _: calls.append('replacement'))

    client._run_on_loop(replace_in_same_turn())
    for tag in ('admitted', 'missing'):
        assert wait_until(lambda: answers(engine, tag))[0]['error']['code'] == 'FX_DENIED'
    assert not calls


def test_no_pipes_while_pending_or_after_prefixed_refusal(engine_factory, connect):
    engine = engine_factory(FEATURES)
    client = connect(engine)
    client.register_function(NAME, lambda _: None, **POLICY_SCHEMA)
    sink = OutputStream.to(io.BytesIO())
    request = {'function_id': NAME, 'payload': sink, 'timeout_ms': 50}
    with pytest.raises(InvocationError) as timed_out:
        client.call(request)
    assert timed_out.value.code == 'TIMEOUT' and not sink._transferred
    settle(client, engine)
    token = engine.frames_of('registerfunction')[-1][PUB]
    engine.deliver({**CASE['rejected_a'], PUB: token})
    with pytest.raises(InvocationError) as refused:
        client.call(request)
    assert refused.value.code == 'FUNCTION_NAMESPACE_CONFLICT'
    engine.deliver({**CASE['accepted_b'], PUB: token})
    settle(client, engine)
    assert not sink._transferred and not client._pending
    assert not any(f.get('function_id') == 'engine::channels::create' for f in engine.frames())


def test_inherited_void_deadline_and_no_disconnected_pipe_replay(engine_factory, connect, monkeypatch):
    engine = engine_factory(FEATURES)
    client = connect(engine)
    local = []
    client.register_function('child', lambda _: local.append(True))

    async def handler(_):
        await client.call_async({'function_id': 'child', 'payload': {}, 'action': {'type': 'void'}, 'timeout_ms': 30})

    client.register_function(NAME, handler)
    settle(client, engine)
    ids = {f['id']: f[PUB] for f in engine.frames_of('registerfunction')}
    for name, token in ids.items():
        engine.deliver({**function_registered(name, local_dispatch=True), PUB: token})
    settle(client, engine)
    assert client._functions['child'].observe.local_dispatch
    send = client._send_json

    async def blocked(ws, payload):
        if json.loads(payload).get('function_id') == 'child':
            await asyncio.Future()
        await send(ws, payload)

    monkeypatch.setattr(client, '_send_json', blocked)
    engine.deliver(invoke(NAME, {}, 'entry', fx_context='scope', publication_id=ids[NAME]))
    assert wait_until(lambda: answers(engine, 'entry'))[0]['error']['code'] == 'TIMEOUT'
    assert not local

    async def disconnected_pipe():
        ws, client._ws = client._ws, None
        try:
            with pytest.raises(InvocationError) as exc:
                await client._create_pipe(require_socket=True)
            assert exc.value.code == 'NOT_CONNECTED'
            assert not any(f.get('function_id') == 'engine::channels::create' for f in client._queue)
        finally:
            client._ws = ws

    client._run_on_loop(disconnected_pipe())
