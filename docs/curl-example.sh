curl -X POST https://your-proxy-domain:8443/api/prompt \
  -H "Content-Type: application/json" \
  -H "X-Client-Token: super-secret-client-token" \
  -H "X-Device-ID: sensor-living-room" \
  -d '{"prompt": "Summarize current room status"}'
