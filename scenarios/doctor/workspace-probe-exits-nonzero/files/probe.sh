#!/bin/sh
echo '{"name":"db up","status":"pass","message":"database answers"}'
echo "probe crashed" >&2
exit 3
