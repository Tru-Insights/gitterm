#!/usr/bin/python3
"""Placeholder stream-json harness: stay busy until stdin closes."""
import json
import os
import select
import sys
from pathlib import Path

if sys.argv[1:] == ['--help']:
    print('  --restricted\n  --strict-mcp-config\n  --safe-mode\n'
          '  --permission-mode <mode> (choices: "default", "manual")')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({'fixture_signed_in': True,
                      'fixture_method': 'fixture_personal',
                      'fixture_plan': 'fixture_pro',
                      'fixture_root': os.environ['CLAUDE_CONFIG_DIR'],
                      'fixture_provider': 'fixture_first_party'}))
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status']:
    print(json.dumps({'authMethod': 'claude.ai',
                      'configDirectory': os.environ['CLAUDE_CONFIG_DIR']}))
    sys.exit(0)


def emit(frame):
    print(json.dumps(frame), flush=True)


users = 0
delta_sent = False
while True:
    if Path('queue-delta').exists() and not delta_sent:
        emit({'type': 'stream_event', 'event': {
            'type': 'content_block_delta', 'index': 0,
            'delta': {'type': 'text_delta', 'text': 'Mid-typing delta'}}})
        delta_sent = True
    if not select.select([sys.stdin], [], [], 0.01)[0]:
        continue
    line = sys.stdin.readline()
    if not line:
        break
    frame = json.loads(line)
    if frame['type'] == 'control_request':
        emit({'type': 'control_response', 'response': {
            'subtype': 'success', 'request_id': frame['request_id'],
            'response': {'commands': [], 'models': [], 'permissionMode': 'default'}}})
    elif frame['type'] == 'user':
        pending = Path('queue-user.pending')
        pending.write_text(json.dumps(frame))
        pending.replace(f'queue-user-{users}.json')
        users += 1
        if users > 1:
            emit({'type': 'command_lifecycle', 'command_uuid': frame['uuid'],
                  'state': 'queued'})
        if users == 1:
            emit({'type': 'system', 'subtype': 'init', 'model': 'synthetic'})
            emit({'type': 'stream_event', 'event': {
                'type': 'content_block_delta', 'index': 0,
                'delta': {'type': 'text_delta', 'text': 'Placeholder working text'}}})
            emit({'type': 'stream_event', 'event': {
                'type': 'content_block_start', 'index': 1, 'content_block': {
                    'type': 'tool_use', 'id': 'placeholder-running-tool',
                    'name': 'Bash', 'input': {'command': 'placeholder'}}}})
