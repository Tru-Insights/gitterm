#!/usr/bin/python3
# Synthetic stream-json peer; never invokes a provider or MCP tool.
import json, os, sys
from pathlib import Path
Path('launch.json').write_text(json.dumps({'argv': sys.argv[1:]}))
turn = 0
for line in sys.stdin:
    message = json.loads(line)
    if message.get('type') == 'control_request':
        response = {'subtype': 'success', 'request_id': message['request_id'], 'response': {}}
        if message['request'].get('subtype') == 'initialize':
            response['response'] = {'commands': [], 'models': [], 'permissionMode': 'default', 'hooks_applied': True}
        print(json.dumps({'type': 'control_response', 'response': response}), flush=True)
    elif message.get('type') == 'user':
        turn += 1
        session = next((a.split('=', 1)[1] for a in sys.argv if a.startswith('--resume=')), 'placeholder-turn-chat')
        content = message['message']['content']
        def boundary(callback, event):
            request_id = f'placeholder-{turn}-{callback}'
            print(json.dumps({'type': 'control_request', 'request_id': request_id, 'request': {'subtype': 'hook_callback', 'callback_id': callback, 'input': {'hook_event_name': event, 'session_id': session}}}), flush=True)
            for reply in sys.stdin:
                response = json.loads(reply)
                if response.get('type') == 'control_response' and response['response']['request_id'] == request_id:
                    return
            raise RuntimeError('host closed before snapshot hook reply')
        boundary('gitterm_turn_start', 'UserPromptSubmit')
        count = int(Path('counter').read_text()) + 1 if Path('counter').exists() else 1
        Path('counter').write_text(str(count))
        Path('file.txt').write_text('turn %d\n' % count)
        projects = Path(os.environ['CLAUDE_CONFIG_DIR']) / 'projects' / 'placeholder'
        projects.mkdir(parents=True, exist_ok=True)
        with (projects / (session + '.jsonl')).open('a') as transcript:
            transcript.write(json.dumps({'type': 'user', 'sessionId': session, 'cwd': str(Path.cwd()), 'message': {'role': 'user', 'content': content}}) + '\n')
            transcript.write(json.dumps({'type': 'ai-title', 'aiTitle': 'Placeholder first-turn title'}) + '\n')
        if any(block.get('text') == 'hold before acknowledgement' for block in content):
            boundary('gitterm_turn_stop', 'Stop')
            Path('before-ack').touch()
            for _ in sys.stdin:
                pass
            sys.exit(0)
        print(json.dumps({'type': 'system', 'subtype': 'init', 'session_id': session, 'model': 'sonnet'}), flush=True)
        boundary('gitterm_turn_stop', 'Stop')
        print(json.dumps({'type': 'result', 'subtype': 'success', 'session_id': session, 'is_error': False, 'result': 'Placeholder reply', 'usage': {}, 'total_cost_usd': 0}), flush=True)
        if any(block.get('text') == 'exit after turn' for block in content):
            sys.exit(0)
