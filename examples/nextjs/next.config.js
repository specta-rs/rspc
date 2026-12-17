/** @type {import('next').NextConfig} */
module.exports = {
  reactStrictMode: true,
  async rewrites() {
    return [
      {
        source: "/rspc/:path*",
        destination: "http://127.0.0.1:4011/rspc/:path*",
      },
    ];
  },
};
