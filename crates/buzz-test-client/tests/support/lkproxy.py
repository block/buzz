# RoomService proxy :7890 -> :7880 for e2e_livekit. While $LKPROXY_FAIL holds a
# room name, ListParticipants for that room answers a Twirp 503 unavailable.
import http.server, urllib.request, json, os, time
FAIL = os.environ["LKPROXY_FAIL"]
def room_of(body):
    # JSON (tests) or protobuf field 1 (relay): the exact room, never a prefix.
    try:
        return json.loads(body)["room"]
    except Exception:
        pass
    if body[:1] != b"\n":
        return None
    n, shift, i = 0, 0, 1
    while True:
        b = body[i]; n |= (b & 0x7F) << shift; i += 1; shift += 7
        if b < 0x80: break
    return body[i:i + n].decode(errors="replace")
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        # FAIL.hold "<room> <secs>": the relay's next listing of that room waits,
        # once (claimed by renaming it to FAIL.held), so later sweeps run on time;
        # FAIL.hold.hit marks that the wait actually ran.
        if self.path.endswith("/ListParticipants") and body[:1] == b"\n" and os.path.exists(FAIL + ".hold"):
            room, secs = open(FAIL + ".hold").read().split()
            if room_of(body) == room:
                try: os.rename(FAIL + ".hold", FAIL + ".held")
                except FileNotFoundError: pass
                else: time.sleep(float(secs)); open(FAIL + ".hold.hit", "w").close()
        if self.path.endswith("/ListParticipants") and os.path.exists(FAIL):
            room = open(FAIL).read().strip()
            if room and room_of(body) == room:
                if body[:1] == b"\n":  # protobuf: the relay, not the test's JSON control
                    open(FAIL + ".hit", "w").close()
                err = b'{"code":"unavailable","msg":"lkproxy injected"}'  # a Twirp error, as LiveKit sends
                self.send_response(503); self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err))); self.end_headers(); self.wfile.write(err); return
        req = urllib.request.Request("http://127.0.0.1:7880" + self.path, data=body, method="POST",
            headers={k: v for k, v in self.headers.items() if k.lower() not in ("host", "content-length")})
        try:
            r = urllib.request.urlopen(req, timeout=10); code, data, ct = r.status, r.read(), r.headers.get("Content-Type")
        except urllib.error.HTTPError as e:
            code, data, ct = e.code, e.read(), e.headers.get("Content-Type")
        self.send_response(code)
        if ct: self.send_header("Content-Type", ct)
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
http.server.ThreadingHTTPServer(("127.0.0.1", 7890), H).serve_forever()
