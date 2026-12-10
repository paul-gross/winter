#!/bin/sh
echo '{"name":"db up","status":"pass","message":"database answers"}'
echo '{"name":"env file","status":"warn","message":"no .env file","remediation":"copy .env.example to .env"}'
echo '{"name":"secrets","status":"fail","message":"secret missing","remediation":"run the secrets script"}'
