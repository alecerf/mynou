## Fixed: IRC follows a nickname the server changes

Some IRC networks rename a client after it connects, for instance to the site username once the invite bot has its request. Mynou kept waiting for answers to the nickname it had asked for, so it missed its invitation and the server's answer to its JOIN, gave up after 30 seconds and connected again, over and over. It now follows the nickname the server gives it and joins the channel.
