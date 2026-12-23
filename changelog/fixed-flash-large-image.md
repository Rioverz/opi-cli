`opi flash program` now sends the image to opi-hub in pieces, and opi-cli sets no size limit on it. An image over about 12 MiB, what one request can carry, used to fail.
