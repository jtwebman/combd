# aws: messages from Amazon SQS and SNS

Each message from an SQS queue or an SNS topic goes to one process of the app,
`handler`. If it answers with a 2xx, the message is done. If it doesn't, or its
node dies, Amazon sends it again: combd keeps nothing, and SQS's own dead-letter
queue takes what never works out.

```sh
cd examples/aws
cat > combd.dev.toml <<'END'
[vars]
SQS_URL = "https://sqs.us-east-1.amazonaws.com/123456789012/orders"
[secrets]
aws-key-id = "AKIA..."
aws-secret-key = "..."
END
combd dev                                              # http://aws.localhost:8080
curl http://aws.localhost:8080/api/messages            # what has come
```

A message may come twice. So `handler` saves each by its id.

## SQS: combd asks

`sqs` runs on a schedule, every minute, and reads the queue for that minute with
long polling. A schedule runs once in the whole fleet and never overlaps
itself, so there's always one reader, and no connection to look after. If its
node dies, another node reads on within about two minutes.

The key needs `sqs:ReceiveMessage` and `sqs:DeleteMessage` on that queue, and
nothing more. Up to ten messages are handled at once. For more, call
`read_queue` several times in one `join_all`.

## SNS: Amazon calls

1. Set `SNS_TOPICS` to your topic's ARN, and deploy.
2. Set the topic's `SignatureVersion` attribute to `2` (SHA-256).
3. Subscribe `https://<your domain>/sns` to it, with raw message delivery off.
   The app confirms it by itself.

Anyone can send to that address, so a message counts only if it's for a topic
you listed, less than an hour old, and signed by Amazon. The certificate, and
the address that confirms a subscription, are fetched only from SNS itself, in
your region (`src/sns.rs`).
