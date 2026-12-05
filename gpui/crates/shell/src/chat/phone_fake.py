#!/usr/bin/python3
import json
import sys
from pathlib import Path

for line in sys.stdin:
    message = json.loads(line)
    with Path('commands.jsonl').open('a') as trace:
        trace.write(json.dumps(message) + '\n')
    if message.get('type') == 'control_request':
        print(json.dumps({'type': 'control_response', 'response': {
            'subtype': 'success', 'request_id': message['request_id'],
            'response': {'models': []}}}), flush=True)
    elif message.get('type') == 'user':
        for text in ['first ', 'second']:
            print(json.dumps({'type': 'stream_event', 'event': {
                'type': 'content_block_delta', 'delta': {
                    'type': 'text_delta', 'text': text}}}), flush=True)
        print(json.dumps({'type': 'control_request', 'request_id': 'permit', 'request': {
            'subtype': 'can_use_tool', 'tool_name': 'Bash', 'tool_use_id': 'tool',
            'input': {'command': 'true'}, 'permission_suggestions': []}}), flush=True)
    elif message.get('type') == 'control_response':
        request_id = message.get('response', {}).get('request_id')
        if request_id == 'permit':
            print(json.dumps({'type': 'control_request', 'request_id': 'question', 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'AskUserQuestion', 'tool_use_id': 'questions',
                'input': {'questions': [
                    {'question': 'Zeta?', 'header': 'Last', 'options': [{'label': 'Two', 'description': 'Second'}]},
                    {'question': 'Alpha?', 'header': 'First', 'options': [{'label': 'One', 'description': 'First'}]}
                ]}, 'permission_suggestions': []}}), flush=True)
        elif request_id == 'question':
            print(json.dumps({'type': 'control_request', 'request_id': 'deny', 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'Bash', 'tool_use_id': 'denied',
                'input': {'command': 'false'}, 'permission_suggestions': []}}), flush=True)
