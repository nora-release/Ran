"""A plain ASGI app served by `uvicorn --reload`: edit it and uvicorn reloads it."""

import json


async def app(scope, receive, send):
    if scope["type"] != "http":
        return
    body = json.dumps({"jobs": ["resize-images", "send-digest"]}).encode()
    status = 200 if scope["path"] == "/jobs" else 404
    await send(
        {
            "type": "http.response.start",
            "status": status,
            "headers": [(b"content-type", b"application/json")],
        }
    )
    await send({"type": "http.response.body", "body": body})
