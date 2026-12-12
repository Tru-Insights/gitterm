#!/usr/bin/env python3
"""Synthetic ACP peer; never loads an account or runs tools."""
import json
import os
import sys

def record(value):
    with open(os.environ['ACP_WORKER_TRACE'], 'a', encoding='utf-8') as trace:
        trace.write(json.dumps(value) + '\n')

def send(value):
    print(json.dumps(dict(jsonrpc='2.0', **value)), flush=True)

def reply(ident, result):
    send(dict(id=ident, result=result))

record(dict(pid=os.getpid(), args=sys.argv[1:], env={key: os.environ.get(key) for key in [
    'GITTERM_V6_TASK_MCP_TOKEN', 'GITTERM_V6_BROWSER_MCP_TOKEN', 'GITTERM_V6_WORKER_NOTIFY_URL']}))
prompt_id = None
turn = 0
for line in sys.stdin:
    frame = json.loads(line)
    record(frame)
    method = frame.get('method')
    ident = frame.get('id')
    if method == 'initialize':
        if os.environ.get('ACP_WORKER_FAIL') == 'handshake':
            send(dict(id=ident, error=dict(code=-32603, message='synthetic startup failure')))
        elif os.environ.get('ACP_WORKER_FAIL') == 'exit':
            sys.exit(7)
        else:
            reply(ident, dict(protocolVersion=1, agentCapabilities=dict(mcpCapabilities=dict(http=True))))
    elif method == 'session/new':
        reply(ident, dict(sessionId='fake-session', configOptions=[dict(
            id='thought_level', category='thought_level', currentValue='low',
            options=[dict(value='low', name='Low'), dict(value='high', name='High')])]))
    elif method in ['session/set_model', 'session/set_config_option']:
        reply(ident, {})
    elif method == 'session/prompt':
        prompt_id = ident
        turn += 1
        for update, text in [('agent_thought_chunk', 'synthetic thinking'), ('agent_message_chunk', 'synthetic answer')]:
            send(dict(method='session/update', params=dict(sessionId='fake-session', update=dict(
                sessionUpdate=update, content=dict(type='text', text=text)))))
        send(dict(id='permission-' + str(turn), method='session/request_permission', params=dict(
            sessionId='fake-session', toolCall=dict(toolCallId='tool-' + str(turn), title='Synthetic tool', kind='execute'),
            options=[dict(optionId='allow', kind='allow_once', name='Allow'), dict(optionId='deny', kind='reject_once', name='Deny')])))
    elif isinstance(ident, str) and ident.startswith('permission-'):
        reply(prompt_id, dict(stopReason='end_turn'))
record(dict(eof=True))
