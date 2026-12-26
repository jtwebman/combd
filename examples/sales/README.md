# sales: messages from Google Pub/Sub, each counted once

Something else publishes a message for each sale. This app reads them from a
subscription and keeps what each customer has spent.

You need a subscription, and a service account that may read it (the role
Pub/Sub Subscriber, on that subscription and nothing else):

```sh
cd examples/sales
gcloud pubsub topics create sales
gcloud pubsub subscriptions create sales --topic=sales --enable-message-ordering
gcloud iam service-accounts create sales-reader
gcloud pubsub subscriptions add-iam-policy-binding sales \
  --member=serviceAccount:sales-reader@<project>.iam.gserviceaccount.com --role=roles/pubsub.subscriber
gcloud iam service-accounts keys create key.json \
  --iam-account=sales-reader@<project>.iam.gserviceaccount.com
```

Put your project in `combd.toml`, and the key in `combd.dev.toml`, which git
doesn't get to see. Then delete `key.json`.

```toml
[secrets]
google-key = '''
{ "type": "service_account", ... }
'''
```

```sh
rustup target add wasm32-wasip1                        # once
combd dev                                              # http://sales.localhost:8080
gcloud pubsub topics publish sales --message='{"customer": "ann", "cents": 1200}'
curl http://sales.localhost:8080/api/customers/ann     # {"cents":1200,"sales":1}
```

How it holds together:

- **`sold`, the source**, pulls from Google and brings each message to `web`.
  It tells Google that a message is done only when `web` says 200.
- **`web`** passes the sale to its customer's object. If that fails, `web`
  says 503, and the message comes again.
- **`customer`, one object each**, keeps every sale by its message's `id`. A
  message can come twice, and it's still one row.
- A message that isn't a sale gets a 200 and a line in the log. It would be as
  wrong the next time, and would come again until Google drops it.
