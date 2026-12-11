"""Real-engine compaction and continuation contracts."""
import json
from threading import Event

from scripts.code_mode_collaboration_acceptance import response_events
from scripts.shadow_frontend.local_backend import request
from .fixture import Fixture, message, turn


def run(codex, emp, root, evidence):
    results = []
    for outcome in ('failed', 'unreported'):
        with Fixture(codex, emp, root/outcome, evidence/outcome) as fixture:
            retained = 'RETAINED_OUTPUT_'+outcome+' '+('context evidence ' * 4000)

            reply = 'FIXTURE_COMPLETE'

            def respond(record):
                record['compaction'] = any(item.get('type') == 'compaction_trigger'
                                           for item in record['body']['input'])
                if record['compaction']:
                    return {'id':'compaction-'+record['response_id'], 'type':'compaction',
                            'encrypted_content':'synthetic-compaction-'+outcome}
                return message(reply)

            def events(item, identity):
                values = list(response_events(item, identity))
                for event in values:
                    if 'response' in event:
                        event['response'].pop('usage', None)
                if item['type'] == 'compaction':
                    return values
                if item['content'][0]['text'] == retained:
                    earlier = message('SUPERSEDED_OUTPUT_'+outcome)
                    earlier.update(id='earlier-'+identity, phase='commentary')
                    for event in values[1:-1]:
                        event['output_index'] = 1
                    values[1:1] = list(response_events(earlier, identity))[1:-1]
                    values[-1]['response']['output'].insert(0, earlier)
                    if outcome == 'failed':
                        values[-1]['type'] = 'response.failed'
                        values[-1]['response']['status'] = 'failed'
                        values[-1]['response']['error'] = {
                            'code':'invalid_request_error', 'message':'Synthetic retained-output failure'}
                else:
                    values[-1]['response']['usage'] = {
                        'input_tokens':1000, 'output_tokens':3, 'total_tokens':1003}
                return values

            fixture.upstream.respond = respond
            fixture.upstream.response_events = events
            fixture.config = 'model_auto_compact_token_limit=2000\n'+fixture.config
            (fixture.home/'config.toml').write_text(fixture.config)
            client = fixture.client()
            started = client.rpc('thread/start', {'model':'gpt-6.1-sol', 'cwd':str(fixture.home),
                                 'approvalPolicy':'never', 'sandbox':'read-only'})['thread']
            assert started['historyMode'] == 'paginated', started['historyMode']
            thread = started['id']
            turn(client, thread, 'BASELINE_WITH_REPORTED_USAGE')
            reply = retained
            retained_turn = client.rpc('turn/start', {
                'threadId':thread, 'input':[{'type':'text', 'text':'RETAIN_OUTPUT'}]})['turn']['id']
            state = client.wait_turn(thread, timeout=30)
            assert state == ('failed' if outcome == 'failed' else 'completed'), (outcome, state)
            reply = 'FIXTURE_COMPLETE'
            client.events.clear()
            turn(client, thread, 'CONTINUE_WITH_RETAINED_OUTPUT')
            compact = [entry for entry in fixture.upstream.requests if entry['compaction']]
            compact_inputs = (json.dumps(entry['body']['input']) for entry in compact)
            assert any(retained in body and 'SUPERSEDED_OUTPUT_'+outcome in body for body in compact_inputs), (
                'Compaction lost retained output', outcome)
            client.close()
            client = fixture.client()
            resumed = client.rpc('thread/resume', {'threadId':thread})
            assert retained in json.dumps(resumed), 'Persisted history lost retained output'
            assert 'SUPERSEDED_OUTPUT_'+outcome in json.dumps(resumed)
            resume_start = len(fixture.upstream.requests)
            turn(client, thread, 'CONTINUE_AFTER_PROCESS_RESUME')
            assert any('CONTINUE_AFTER_PROCESS_RESUME' in json.dumps(entry['body']['input'])
                       for entry in fixture.upstream.requests[resume_start:] if not entry['compaction']), (
                'Resumed input did not reach upstream', outcome)
            records = [entry for entry in fixture.upstream.requests if not entry['compaction']]
            status, calls = request(fixture.base+'/api/calls', headers=fixture.headers)
            assert status == 200, calls
            unreported = [row for row in calls['records'] if row.get('turn_id') == retained_turn]
            assert unreported, (outcome, retained_turn)
            assert all(row.get('input_tokens') is None and row.get('output_tokens') is None
                       for row in unreported), unreported
            result = {'outcome':outcome, 'passed':True, 'requests':len(fixture.upstream.requests),
                      'generation_requests':len(records), 'history_mode':started['historyMode'],
                      'compactions':len(compact), 'retained_output_bytes':len(retained.encode()),
                      'unknown_usage_preserved':True, 'process_resume':True}
            (evidence/outcome/'result.json').write_text(json.dumps(result, indent=2)+'\n')
            print(json.dumps(result), flush=True)
            results.append(result)
    return results


def steer_during_compaction(codex, emp, root, evidence):
    steer = 'CONTINUE_WITH_NEW_DIRECTION'
    compaction_started = Event()
    finish_compaction = Event()
    with Fixture(codex, emp, root, evidence) as fixture:
        def respond(record):
            if any(item['type'] == 'compaction_trigger' for item in record['body']['input']):
                record['compaction'] = True
                compaction_started.set()
                assert finish_compaction.wait(15), 'Steer was not submitted during compaction'
                return {'id':'compaction-fixture', 'type':'compaction',
                        'encrypted_content':'synthetic-steering-checkpoint'}
            if not compaction_started.is_set() and record['body'].get('generate') is not False:
                return {'id':'fixture-tool', 'type':'function_call', 'name':'fixture_unavailable_tool',
                        'call_id':'fixture-tool-call', 'arguments':'{}', 'status':'completed'}
            return message()

        def events(item, identity):
            events = list(response_events(item, identity))
            if item['type'] == 'function_call':
                events[-1]['response']['usage'] = {
                    'input_tokens':6000, 'output_tokens':10, 'total_tokens':6010}
            return events

        fixture.upstream.respond = respond
        fixture.upstream.response_events = events
        config = 'model_auto_compact_token_limit=2000\n' + fixture.config.replace(
            'async_compaction=false', 'async_compaction=false\ninstant_interrupt=true')
        (fixture.home/'config.toml').write_text(config)
        client = fixture.client()
        thread = client.rpc('thread/start', {'model':'gpt-6.1-sol', 'cwd':str(fixture.home),
                            'approvalPolicy':'never', 'sandbox':'read-only'})['thread']['id']
        turn_id = client.rpc('turn/start', {'threadId':thread, 'input':[
            {'type':'text', 'text':'START_COMPACTION_STEERING_FIXTURE'}]})['turn']['id']
        try:
            assert compaction_started.wait(10), 'Expected automatic compaction during the active turn'
            resume_start = len(fixture.upstream.requests)
            accepted = client.rpc('turn/steer', {'threadId':thread, 'expectedTurnId':turn_id,
                                  'input':[{'type':'text', 'text':steer}]}, timeout=10)
            assert accepted['turnId'] == turn_id
        finally:
            finish_compaction.set()
        assert client.wait_turn(thread, timeout=30) == 'completed'
        requests = fixture.upstream.requests
        first_after = next((entry for entry in requests[resume_start:]
                            if not entry.get('compaction') and entry['body'].get('generate') is not False), None)
        assert first_after is not None, 'Expected inference after compaction'
        texts = [part.get('text') for item in first_after['body']['input'] if item.get('role') == 'user'
                 for part in item['content']]
        steer_count = texts.count(steer)
        assert steer_count == 1, f'First request after compaction contained {steer_count} steering messages'
        return {'requests':len(requests), 'compactions':sum(bool(r.get('compaction')) for r in requests),
                'steers_in_first_request':steer_count}
