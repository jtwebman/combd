#!/bin/sh
# Makes the messages the tests check: a key and certificate that stand in for
# Amazon's, and what SNS sends, signed with it. The key isn't kept.
set -eu
cd "$(dirname "$0")"
key=$(mktemp) && trap 'rm -f "$key"' EXIT
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$key" -out cert.pem -days 36500 -subj "/CN=sns.example" 2>/dev/null
topic=arn:aws:sns:us-east-1:123456789012:news at=2026-12-24T08:16:36.789Z url=https://sns.us-east-1.amazonaws.com
sig() { openssl dgst -sha256 -sign "$key" | openssl base64 -A; }
rest="\"Timestamp\":\"$at\",\"TopicArn\":\"$topic\",\"SignatureVersion\":\"2\",\"SigningCertURL\":\"$url/SimpleNotificationService-1.pem\""
s=$(printf 'Message\nhello\nMessageId\nm1\nTimestamp\n%s\nTopicArn\n%s\nType\nNotification\n' $at $topic | sig)
echo "{\"Type\":\"Notification\",\"MessageId\":\"m1\",\"Message\":\"hello\",$rest,\"Signature\":\"$s\"}" >note.json
s=$(printf 'Message\nhello\nMessageId\nm2\nSubject\na subject\nTimestamp\n%s\nTopicArn\n%s\nType\nNotification\n' $at $topic | sig)
echo "{\"Type\":\"Notification\",\"MessageId\":\"m2\",\"Subject\":\"a subject\",\"Message\":\"hello\",$rest,\"Signature\":\"$s\"}" >subject.json
s=$(printf 'Message\nconfirm\nMessageId\nm3\nSubscribeURL\n%s/?Action=ConfirmSubscription\nTimestamp\n%s\nToken\nt\nTopicArn\n%s\nType\nSubscriptionConfirmation\n' $url $at $topic | sig)
echo "{\"Type\":\"SubscriptionConfirmation\",\"MessageId\":\"m3\",\"Message\":\"confirm\",\"Token\":\"t\",\"SubscribeURL\":\"$url/?Action=ConfirmSubscription\",$rest,\"Signature\":\"$s\"}" >confirm.json
