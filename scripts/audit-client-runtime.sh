#!/bin/bash
# G5 rootless gate and installed release proof. Run Endpoint Security modes
# on the gate Mac from a dedicated terminal.
# In System Settings > Privacy & Security > Full Disk Access, enable that
# terminal and relaunch it. Use visudo to create an include under /etc/sudoers.d
# containing the following, replacing gateuser with the gate account:
#   gateuser ALL=(root) NOPASSWD: /usr/bin/eslogger
# Validate the include and the complete configuration with visudo -cf and
# visudo -c respectively. To revoke, remove the entry through visudo, check
# the complete configuration again, and turn off Full Disk Access for the
# terminal. Captures contain system-wide paths and exec data. Keep scratch
# private and share the audit output, which contains only followed events.
set -euo pipefail
case "${1:-}" in
    idle)
        shift
        exec python3 -B "$(dirname "$0")/audit-client-idle.py" "$@"
        ;;
    release|mark|finish)
        exec python3 -B "$(dirname "$0")/client_audit_release.py" "$@"
        ;;
    *)
        exec python3 -B "$(dirname "$0")/client_audit_capture.py" "$@"
        ;;
esac
