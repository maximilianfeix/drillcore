# An image with typical mistakes. The key is made up.
FROM alpine:3.23
WORKDIR /srv/shop
COPY package.json server.js ./
COPY example.env .env
RUN apk add --no-cache nodejs npm && npm install --omit=dev
RUN npm run build && rm .env
RUN apk del npm && rm -r /root/.npm
CMD ["node", "server.js"]
