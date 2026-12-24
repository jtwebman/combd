# preview: HTTP requests to the outside

Give it a link, and it fetches the page and answers with its title. One
async worker (`cell_async!`) waits on many pages at once.

People paste any link, so its `fetch` list in `combd.toml` is `["*"]`. That
means the internet only. A link to `http://127.0.0.1/`, to a private
address, or to a page that redirects to one is refused by the node.

```sh
cd examples/preview
combd dev                                              # http://preview.localhost:8080
curl 'http://preview.localhost:8080/api/preview?https://example.com/'
curl 'http://preview.localhost:8080/api/preview?http://169.254.169.254/'
```
