Here's where the greeting work stands:

```agent-hub-cards
{"kind": "work-items", "title": "Greeting work", "items": [
  {"ticket": "t1", "review": "r1", "facts": [{"label": "Preview", "value": "https://t1.preview.example.com"}],
   "actions": [{"do": "approve"}, {"do": "open", "url": "https://t1.preview.example.com", "label": "Try it"}]},
  {"ticket": "t2", "facts": [{"label": "Preview", "value": "—"}], "note": "vault only, not deployed",
   "actions": [{"do": "start"}]},
  {"ticket": "t3", "facts": [{"label": "Preview", "value": "https://t3.preview.example.com"}]},
  {"ticket": "t4", "facts": [{"label": "Preview", "value": "—"}]},
  {"ticket": "t5", "facts": [{"label": "Preview", "value": "—"}], "note": "waits on the copy"}
], "actions": [{"do": "reply", "label": "Start the next three", "message": "Start t2, t3 and t5"}]}
```

The rest can start once the copy is in.
