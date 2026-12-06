## Fixed: A quiet IRC channel no longer drops the connection

When an announce channel stayed quiet and the server sent no PING of its own for the source's idle timeout (3 minutes by default), Mynou took the connection for dead and connected again, every few minutes, which a server may throttle. Once a joined connection has been quiet for half its idle timeout, Mynou now sends the server a PING, and the server's answer keeps the connection.
